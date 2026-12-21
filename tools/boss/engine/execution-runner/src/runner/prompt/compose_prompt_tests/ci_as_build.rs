//! The `ci_as_build` treatment: the PR's CI replaces the full local build and
//! test pass before a push, for implementation and conflict-resolution runs.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_execution_prompt, design_task,
    revision_execution, revision_task_with_created_via, sample_conflict_attempt,
};
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use boss_protocol::ExecutionKind;
use std::path::Path;

const PR: &str = "https://github.com/org/repo/pull/77";
const HEADING: &str = "## CI is your build";
const CONTROL_BAZEL_GATE: &str = "## Pre-push build gate (Bazel workspace)";
const CONTROL_CONFLICT_GATE: &str = "merge correctness";
const CONTROL_REBASE_SENTENCE: &str =
    "re-run the builds and tests affected by the upstream changes and conflict resolutions before pushing";
const TREATED_REBASE_SENTENCE: &str = "push after a rebase without a full local rebuild";

/// A local workspace directory that is a Bazel workspace and, when
/// `buildkite`, also runs Buildkite CI.
fn workspace(buildkite: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("MODULE.bazel"), "").unwrap();
    if buildkite {
        std::fs::create_dir(dir.path().join(".buildkite")).unwrap();
    }
    dir
}

fn compose(
    execution: &WorkExecution,
    work_item: &WorkItem,
    workspace_path: &Path,
    bazel_workspace: Option<bool>,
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
        .maybe_bazel_workspace(bazel_workspace)
        .pr_template_set(&templates);
    compose_execution_prompt(if is_conflict {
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
        revision_task_with_created_via(None, "merge-conflict:crz_frag_01"),
    )
}

#[test]
fn ineligible_implementation_runs_keep_the_full_local_gate() {
    let dir = workspace(false);
    for (execution, work_item) in implementation_cases() {
        let prompt = compose(&execution, &work_item, dir.path(), Some(true));
        assert!(!prompt.contains(HEADING), "{:?}", execution.kind);
        assert!(prompt.contains(CONTROL_BAZEL_GATE), "{:?}", execution.kind);
    }
    let (execution, work_item) = conflict_case();
    let prompt = compose(&execution, &work_item, dir.path(), Some(true));
    assert!(!prompt.contains(HEADING));
    assert!(prompt.contains(CONTROL_CONFLICT_GATE), "{prompt}");
}

#[test]
fn treated_implementation_runs_push_then_wait_for_ci_instead_of_a_full_local_gate() {
    let dir = workspace(true);
    for (execution, work_item) in implementation_cases() {
        let prompt = compose(&execution, &work_item, dir.path(), Some(true));
        let kind = execution.kind.clone();
        assert_eq!(prompt.matches(HEADING).count(), 1, "{kind:?}");
        assert!(!prompt.contains(CONTROL_BAZEL_GATE), "{kind:?}: control gate must go");
        assert!(
            !prompt.contains("you MUST run a clean local build and test"),
            "{kind:?}: control requirement must go"
        );
        for wanted in [
            "check once with `gh pr checks <pr-number>`",
            "The run does not end at the push",
            "fix the cause in this session",
            "Repeat until CI is green",
            "You are finished only when CI is green",
            "pre-existing or environmental",
            "individual targets locally",
            "cube runs `checkleft run` in its push gate; do not run a separate pass first",
            "except a mechanical file-count refactor the target repo documents",
        ] {
            assert!(prompt.contains(wanted), "{kind:?}: missing {wanted}");
        }
    }
}

#[test]
fn treated_conflict_resolution_runs_resolve_push_then_wait_for_ci() {
    let dir = workspace(true);
    let (execution, work_item) = conflict_case();
    let prompt = compose(&execution, &work_item, dir.path(), Some(true));
    assert_eq!(prompt.matches(HEADING).count(), 1);
    assert!(
        !prompt.contains(CONTROL_CONFLICT_GATE),
        "the merge-correctness local build must go"
    );
    for wanted in [
        "the merge-correctness build and affected-test run you would otherwise do before pushing the resolution",
        "then push the resolution",
        "check once with `gh pr checks <pr-number>`",
        "Repeat until CI is green",
        "push with `\"$CUBE_BIN\" pr update --branch <branch>`; the PR's CI run is the build",
    ] {
        assert!(prompt.contains(wanted), "missing {wanted}");
    }
    assert!(
        !prompt.contains("run the full build and test gate"),
        "treated conflict revisions must not be told to run the full gate"
    );
    let control = compose(&execution, &work_item, workspace(false).path(), Some(true));
    assert!(
        control.contains("run the full build and test gate before"),
        "control keeps Step C"
    );
}

#[test]
fn the_treated_gate_keeps_the_blocked_exit_and_background_wait_declaration() {
    let dir = workspace(true);
    for (execution, work_item) in implementation_cases() {
        let prompt = compose(&execution, &work_item, dir.path(), Some(true));
        let section = &prompt[prompt.find(HEADING).unwrap()..];
        for wanted in [
            "attributable to your change but you cannot fix it",
            "propose blocked --reason",
            "run `\"$BOSS_BIN\" propose wait",
            "Never keep a turn open to poll a running command",
        ] {
            assert!(section.contains(wanted), "{:?}: missing {wanted}", execution.kind);
        }
    }
}

#[test]
fn the_treated_section_quotes_the_rules_file_phrases_it_overrides() {
    let dir = workspace(true);
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let treated = compose(&task, &chore_without_pr(), dir.path(), Some(true));
    let rules = crate::worker_setup::render_claude_md(
        &crate::worker_setup::WorkerSetupInput::builder()
            .run_id("run")
            .lease_id("lease")
            .workspace_path(std::path::PathBuf::from("/tmp/ws"))
            .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
            .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
            .execution_kind("task_implementation")
            .worker_kind(crate::worker_setup::WorkerKind::Standard)
            .build(),
        "",
        ".claude",
    );
    // The rules file hard-wraps its prose; compare on whitespace-normalised text.
    let rules = rules.split_whitespace().collect::<Vec<_>>().join(" ");
    for phrase in [
        super::super::ci_as_build::RULES_FILE_NO_CI_WAIT_PHRASE,
        super::super::ci_as_build::RULES_FILE_AFTER_REBASE_PHRASE,
    ] {
        assert!(rules.contains(phrase), "the rules file must still say: {phrase}");
        assert!(
            treated.contains(&format!("\"{phrase}\"")),
            "the section must quote: {phrase}"
        );
    }
}

#[test]
fn the_after_rebase_build_step_changes_in_the_prompts_rebase_section() {
    let dir = workspace(true);
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let control = compose(&task, &chore_without_pr(), workspace(false).path(), Some(true));
    let treated = compose(&task, &chore_without_pr(), dir.path(), Some(true));
    assert!(control.contains("Before every PR branch push"));
    assert!(!control.contains(TREATED_REBASE_SENTENCE));
    assert!(treated.contains(TREATED_REBASE_SENTENCE));
    // The section after the rebase fragment quotes the rules-file sentence it overrides; the
    // rebase fragment itself must not carry it.
    let rebase_part = &treated[..treated.find(HEADING).unwrap()];
    assert!(!rebase_part.contains(CONTROL_REBASE_SENTENCE));
    // The long rebase contract lives in rules; both workflows keep its pointer.
    assert!(treated.contains("Before every PR branch push"));
    assert!(!treated.contains("### Before every PR branch push"));
}

#[test]
fn the_treatment_names_the_ci_remediation_wait_command_and_nothing_else() {
    let dir = workspace(true);
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let treated = compose(&task, &chore_without_pr(), dir.path(), Some(true));
    let start = treated.find(HEADING).unwrap();
    let section = &treated[start..];
    assert!(section.contains("`gh pr checks <pr-number>`"));
    assert!(!section.contains("--watch"), "{section}");
    assert!(!section.contains("do not end your turn"), "{section}");
    assert!(
        !section.contains("gh run watch"),
        "must not rely on a command another experiment blocks"
    );
}

#[test]
fn ineligible_launches_keep_local_validation() {
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let item = chore_without_pr();
    let with_buildkite = workspace(true);
    let without_buildkite = workspace(false);
    let local = compose(&task, &item, without_buildkite.path(), Some(true));
    assert!(local.contains(CONTROL_BAZEL_GATE));
    assert!(!local.contains(HEADING));
    // Not a Bazel workspace.
    let non_bazel = compose(&task, &item, with_buildkite.path(), Some(false));
    assert!(!non_bazel.contains(HEADING));
    assert!(non_bazel.contains("Pre-push build gate (non-Bazel repository)"));
    assert!(non_bazel.contains("you MUST run the repo's own documented compile, type-check and test commands"));
    // Unresolved build system: a missing path is not evidence of Bazel or Buildkite.
    assert!(!compose(&task, &item, Path::new("/nonexistent/workspace"), None).contains(HEADING));
}

#[test]
fn remote_workspaces_and_non_standard_kinds_are_never_treated() {
    let dir = workspace(true);
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let remote = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&task)
            .work_item(&chore_without_pr())
            .workspace_path(dir.path())
            .bazel_workspace(true)
            .remote_workspace(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(!remote.contains(HEADING));

    for (kind, work_item) in [
        (ExecutionKind::ProjectDesign, design_task()),
        (ExecutionKind::InvestigationImplementation, chore_without_pr()),
        (ExecutionKind::PrReview, chore_with_pr(PR)),
        (ExecutionKind::CiRemediation, chore_with_pr(PR)),
    ] {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let mut ci_build = false;
        let treated = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(dir.path())
                .bazel_workspace(true)
                .ci_build_decision(&mut ci_build)
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .build(),
        );
        assert!(!ci_build, "{kind:?}: no CI build section was composed");
        assert!(!treated.contains(HEADING), "{kind:?}");
        assert!(
            !treated.contains(TREATED_REBASE_SENTENCE),
            "{kind:?}: must not point at a section it never receives"
        );
    }
}

#[test]
fn the_default_is_the_ci_build_prompt_and_the_worker_is_not_told_about_the_experiment() {
    let dir = workspace(true);
    for (execution, work_item) in implementation_cases() {
        let default = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(dir.path())
                .bazel_workspace(true)
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .build(),
        );
        assert_eq!(default.matches(HEADING).count(), 1, "{:?}", execution.kind);
        assert!(!default.contains(CONTROL_BAZEL_GATE));
    }
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let treated = compose(&task, &chore_without_pr(), dir.path(), Some(true));
    let lowered = treated.to_lowercase();
    for hidden in ["experiment", "treatment", "control arm", "ci_as_build", "a/b"] {
        assert!(!lowered.contains(hidden), "the worker must not be told about {hidden}");
    }
    assert_no_forbidden_prose("treated task prompt", &treated);
}

#[test]
fn the_end_turn_kill_switch_restores_the_in_turn_ci_watch() {
    let dir = workspace(true);
    let mut task = base_execution();
    task.kind = ExecutionKind::TaskImplementation;
    let treated = compose(&task, &chore_without_pr(), dir.path(), Some(true));
    let restored = crate::turn_end_wording::restore_in_turn_polling(&treated);
    assert!(
        restored.contains("\"$BOSS_BIN\" pr checks --wait --timeout 2h"),
        "{restored}"
    );
    assert!(
        restored.contains("do not end your turn while the checks are still running"),
        "{restored}"
    );
    assert!(!restored.contains("Never keep a turn open to poll"), "{restored}");
}
