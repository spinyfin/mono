//! The `exploration_subagent` treatment for Claude: one worker rule telling a
//! local Claude Standard worker to delegate "where does X live" codebase
//! discovery to the cheap-model exploration subagent and always re-read exact
//! lines before editing. Reviewers, other restricted kinds, other drivers,
//! remote workspaces, and control prompts must not change.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_execution_prompt, design_task,
    sample_ci_attempt,
};
use crate::driver::claude::EXPLORATION_SUBAGENT_NAME;
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use crate::worker_setup::{WorkerKind, worker_kind_for_execution};
use boss_protocol::ExecutionKind;

const RULE: &str = "**Codebase exploration.**";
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

fn apply(prompt: &str, treated: bool, driver: &str, kind: &ExecutionKind, remote_workspace: bool) -> String {
    super::super::with_exploration_subagent_rule(prompt.to_owned(), treated, driver, kind, remote_workspace)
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
fn only_a_treated_local_claude_standard_worker_gets_the_routing_rule() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose(&execution, &work_item);
        let standard = worker_kind_for_execution(&kind) == WorkerKind::Standard;

        assert_eq!(
            apply(&prompt, true, "claude", &kind, false).matches(RULE).count(),
            usize::from(standard),
            "{kind:?}: the rule is for local Claude Standard workers only"
        );
        assert_eq!(
            apply(&prompt, true, "claude", &kind, true),
            prompt,
            "{kind:?}: remote workspaces must not be told to invoke an unshipped subagent"
        );
        for driver in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
            assert_eq!(
                apply(&prompt, true, driver, &kind, false),
                prompt,
                "{kind:?} on {driver}"
            );
        }
        assert_eq!(
            apply(&prompt, false, "claude", &kind, false),
            prompt,
            "{kind:?}: control"
        );
    }
}

#[test]
fn control_prompts_carry_no_exploration_rule() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        assert_eq!(compose(&execution, &work_item).matches(RULE).count(), 0, "{kind:?}");
    }
}

#[test]
fn the_rule_is_the_only_difference_and_sits_under_the_opening_line() {
    let kind = ExecutionKind::TaskImplementation;
    let untreated = compose(&base_execution(), &chore_without_pr());
    let treated = apply(&untreated, true, "claude", &kind, false);
    assert_eq!(
        treated,
        super::super::tool_use::with_exploration_subagent_directive(untreated.clone())
    );
    let (opening, _) = untreated.split_once('\n').unwrap();
    assert!(
        treated.starts_with(&format!("{opening}\n\n{RULE}")),
        "the rule follows the opening line, got: {}",
        &treated[..treated.len().min(400)]
    );
}

#[test]
fn the_rule_names_the_subagent_requires_rereading_and_leaks_no_internal_terms() {
    let rule = super::super::tool_use::exploration_subagent_directive();
    for wanted in [
        "where does X live",
        &format!("`{EXPLORATION_SUBAGENT_NAME}`"),
        "Do not delegate reasoning",
        "re-read the exact lines of any file yourself before editing",
    ] {
        assert!(rule.contains(wanted), "missing {wanted} in {rule}");
    }
    let lowered = rule.to_lowercase();
    for hidden in ["experiment", "treatment", "control arm", "exploration_subagent", "a/b"] {
        assert!(!lowered.contains(hidden), "the worker must not be told about {hidden}");
    }
    let treated = apply(
        &compose(&base_execution(), &chore_without_pr()),
        true,
        "claude",
        &ExecutionKind::TaskImplementation,
        false,
    );
    assert_no_forbidden_prose("treated exploration_subagent prompt", &treated);
}
