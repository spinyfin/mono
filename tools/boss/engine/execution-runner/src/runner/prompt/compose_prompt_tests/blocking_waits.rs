//! The `blocking_waits` treatment for Claude: one worker rule telling a
//! Standard worker how to handle a command that outlasts the foreground
//! limit. Control text must not change.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_execution_prompt, design_task,
    sample_ci_attempt,
};
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use crate::worker_setup::{WorkerKind, worker_kind_for_execution};
use boss_protocol::ExecutionKind;

const RULE: &str = "**Long commands.**";
const PR: &str = "https://github.com/org/repo/pull/42";

fn compose(execution: &WorkExecution, work_item: &WorkItem) -> String {
    let attempt = sample_ci_attempt();
    compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(execution)
            .work_item(work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    )
}

fn apply(prompt: &str, treated: bool, driver: &str, kind: &ExecutionKind) -> String {
    super::super::with_blocking_waits_rule(prompt.to_owned(), treated, driver, kind)
}

fn cases() -> Vec<(ExecutionKind, WorkItem)> {
    vec![
        (ExecutionKind::TaskImplementation, chore_without_pr()),
        (ExecutionKind::ChoreImplementation, chore_without_pr()),
        (ExecutionKind::InvestigationImplementation, chore_without_pr()),
        (ExecutionKind::RevisionImplementation, chore_with_pr(PR)),
        (ExecutionKind::ConflictResolution, chore_with_pr(PR)),
        (ExecutionKind::CiRemediation, chore_with_pr(PR)),
        (ExecutionKind::ProjectDesign, design_task()),
        (ExecutionKind::PrReview, chore_with_pr(PR)),
        (ExecutionKind::PrReviewGuide, chore_with_pr(PR)),
        (ExecutionKind::AnswerAgent, chore_without_pr()),
        (ExecutionKind::AutomationTriage, chore_without_pr()),
        (ExecutionKind::Progression, chore_without_pr()),
    ]
}

#[test]
fn a_treated_claude_standard_worker_gets_the_rule_once_and_nothing_else_does() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose(&execution, &work_item);
        let standard = worker_kind_for_execution(&kind) == WorkerKind::Standard;
        assert_eq!(
            apply(&prompt, true, "claude", &kind).matches(RULE).count(),
            usize::from(standard),
            "{kind:?}: the rule is for Standard workers only"
        );
        for driver in ["codex", "grok", "agy"] {
            assert_eq!(apply(&prompt, true, driver, &kind), prompt, "{kind:?} on {driver}");
        }
        assert_eq!(apply(&prompt, false, "claude", &kind), prompt, "{kind:?}: control");
    }
}

#[test]
fn the_composed_control_prompt_carries_no_rule_and_keeps_the_foreground_text() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        assert_eq!(compose(&execution, &work_item).matches(RULE).count(), 0, "{kind:?}");
    }
    // The foreground sentence is the control text the treatment sits beside.
    let prompt = compose(&base_execution(), &chore_without_pr());
    let control = "Prefer to run every long-running build-class command (Bazel, checkleft, tests, etc.) in the FOREGROUND and read its exit code directly.";
    assert_eq!(prompt.matches(control).count(), 1);
    assert_eq!(
        apply(&prompt, true, "claude", &ExecutionKind::TaskImplementation)
            .matches(control)
            .count(),
        1,
        "the treatment leaves the foreground text in place for shorter commands"
    );
}

#[test]
fn the_rule_is_the_only_difference_and_sits_under_the_opening_line() {
    let kind = ExecutionKind::TaskImplementation;
    let untreated = compose(&base_execution(), &chore_without_pr());
    let treated = apply(&untreated, true, "claude", &kind);
    assert_eq!(
        treated,
        super::super::tool_use::with_long_command_directive(untreated.clone())
    );
    let (opening, _) = untreated.split_once('\n').unwrap();
    assert!(
        treated.starts_with(&format!("{opening}\n\n{RULE}")),
        "the rule follows the opening line, got: {}",
        &treated[..treated.len().min(400)]
    );
}

#[test]
fn the_rule_reuses_the_shared_wait_declaration() {
    let rule = super::super::tool_use::long_command_directive();
    let declaration =
        crate::prompt_fragments::background_wait_declaration(boss_engine_worker_bin::WORKER_BOSS_INVOCATION);
    assert!(rule.contains(&declaration), "{rule}");
    assert!(rule.contains("propose wait --reason"), "{rule}");
}

#[test]
fn the_rule_names_the_habit_and_its_exception_and_nothing_about_why_it_is_there() {
    let rule = super::super::tool_use::long_command_directive();
    for wanted in [
        "cut off after ten minutes",
        "`run_in_background`",
        "end your turn",
        "You are resumed when the background command exits",
        "finish within ten minutes stays in the foreground",
    ] {
        assert!(rule.contains(wanted), "missing {wanted}");
    }
    let lowered = rule.to_lowercase();
    for hidden in ["experiment", "treatment", "control arm", "blocking_waits", "a/b"] {
        assert!(!lowered.contains(hidden), "the worker must not be told about {hidden}");
    }
    let treated = apply(
        &compose(&base_execution(), &chore_without_pr()),
        true,
        "claude",
        &ExecutionKind::TaskImplementation,
    );
    assert_no_forbidden_prose("treated task prompt", &treated);
}
