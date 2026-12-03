//! The terse worker output rule: one worker rule, for Standard workers only.
//! It rides the driver's instruction channel when the driver has one, so the
//! composed brief never carries it; a driver with no such channel gets it at
//! the top of the prompt after the driver is resolved.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_execution_prompt, design_task,
    sample_ci_attempt,
};
use crate::prose_vocabulary::assert_no_forbidden_prose;
use crate::work::{WorkExecution, WorkItem};
use crate::worker_setup::{WorkerKind, worker_kind_for_execution};
use boss_protocol::ExecutionKind;

const RULE: &str = "**Do not narrate between tool calls.**";
const PR: &str = "https://github.com/org/repo/pull/42";
/// A driver with no instruction channel, so it gets the prompt-top fallback.
const FALLBACK_DRIVER: &str = "agy";
const CHANNEL_DRIVERS: [&str; 3] = ["claude", "codex", "grok"];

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
    super::super::with_terse_worker_output_rule(prompt.to_owned(), treated, driver, kind)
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
fn the_composed_brief_never_carries_the_rule() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        assert_eq!(compose(&execution, &work_item).matches(RULE).count(), 0, "{kind:?}");
    }
}

#[test]
fn only_a_treated_standard_worker_on_a_driver_without_a_channel_gets_the_prompt_rule() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let standard = worker_kind_for_execution(&kind) == WorkerKind::Standard;
        let prompt = compose(&execution, &work_item);
        assert_eq!(
            apply(&prompt, true, FALLBACK_DRIVER, &kind).matches(RULE).count(),
            usize::from(standard),
            "{kind:?}: the rule is for Standard workers only"
        );
        assert_eq!(
            apply(&prompt, false, FALLBACK_DRIVER, &kind),
            prompt,
            "{kind:?} control"
        );
        for driver in CHANNEL_DRIVERS {
            assert_eq!(
                apply(&prompt, true, driver, &kind),
                prompt,
                "{kind:?} {driver}: the instruction channel carries the rule, not the prompt"
            );
        }
    }
}

#[test]
fn the_recorded_channel_names_where_the_rule_went() {
    use crate::effort::{WORKER_OUTPUT_CHANNEL_INSTRUCTIONS, WORKER_OUTPUT_CHANNEL_PROMPT};
    let channel = |treated, driver, kind| super::super::worker_output_channel(treated, driver, kind);
    for driver in CHANNEL_DRIVERS {
        assert_eq!(
            channel(true, driver, &ExecutionKind::TaskImplementation),
            Some(WORKER_OUTPUT_CHANNEL_INSTRUCTIONS),
            "{driver}"
        );
        assert_eq!(
            channel(false, driver, &ExecutionKind::TaskImplementation),
            None,
            "{driver}"
        );
    }
    assert_eq!(
        channel(true, FALLBACK_DRIVER, &ExecutionKind::TaskImplementation),
        Some(WORKER_OUTPUT_CHANNEL_PROMPT)
    );
    // A kind that is not a Standard worker carries no rule, so nothing is recorded.
    for driver in CHANNEL_DRIVERS.into_iter().chain([FALLBACK_DRIVER]) {
        assert_eq!(channel(true, driver, &ExecutionKind::PrReview), None, "{driver}");
    }
}

#[test]
fn the_prompt_rule_is_the_only_difference_and_sits_under_the_opening_line() {
    let execution = base_execution();
    let work_item = chore_without_pr();
    let untreated = compose(&execution, &work_item);
    let treated = apply(&untreated, true, FALLBACK_DRIVER, &execution.kind);
    assert_eq!(
        treated,
        super::super::tool_use::with_terse_worker_output_directive(untreated.clone())
    );
    let (opening, _) = untreated.split_once('\n').unwrap();
    assert!(
        treated.starts_with(&format!("{opening}\n\n{RULE}")),
        "the rule follows the opening line, got: {}",
        &treated[..treated.len().min(400)]
    );
}

#[test]
fn the_rule_targets_narration_preserves_deliverables_and_is_driver_neutral() {
    let execution = base_execution();
    let untreated = compose(&execution, &chore_without_pr());
    let treated = apply(&untreated, true, FALLBACK_DRIVER, &execution.kind);
    for wanted in [
        "No one is watching your terminal.",
        "invoke tools directly",
        "commit messages",
        "PR titles and bodies",
        "design or investigation documents",
        "direct replies to questions or probes",
        "required structured markers or final-output sections intact",
    ] {
        assert!(treated.contains(wanted), "missing {wanted}");
        assert!(
            super::super::TERSE_WORKER_OUTPUT_DIRECTIVE.contains(wanted),
            "the instruction-channel text must carry {wanted}"
        );
    }
    // One text for every delivery channel, with no stray padding for a flag value.
    assert_eq!(
        super::super::TERSE_WORKER_OUTPUT_DIRECTIVE,
        super::super::TERSE_WORKER_OUTPUT_DIRECTIVE.trim()
    );
    let lowered = treated.to_lowercase();
    for hidden in ["experiment", "treatment", "control arm", "terse_worker_output", "a/b"] {
        assert!(!lowered.contains(hidden), "the worker must not be told about {hidden}");
    }
    let lowered_rule = super::super::TERSE_WORKER_OUTPUT_DIRECTIVE.to_lowercase();
    for hidden in ["claude", "codex", "grok", "agy", "antigravity"] {
        assert!(
            !lowered_rule.contains(hidden),
            "the terse-output rule must stay driver-neutral: found {hidden}"
        );
    }
    assert_no_forbidden_prose("treated task prompt", &treated);
}
