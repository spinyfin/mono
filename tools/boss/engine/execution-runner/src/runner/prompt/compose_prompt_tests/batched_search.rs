//! The dropped `batched_search` treatment must not reappear in any worker brief.

use super::{
    ExecutionPromptParams, base_execution, chore_with_pr, chore_without_pr, compose_execution_prompt, design_task,
    sample_ci_attempt,
};
use crate::work::{WorkExecution, WorkItem};
use boss_protocol::ExecutionKind;

const RULE: &str = "**Batch independent tool calls.**";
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
fn no_worker_brief_contains_the_dropped_batching_rule() {
    for (kind, work_item) in cases() {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose(&execution, &work_item);
        assert!(
            !prompt.contains(RULE),
            "{kind:?} must not teach the dropped batched_search rule"
        );
        let lowered = prompt.to_lowercase();
        assert!(
            !lowered.contains("batch independent tool calls"),
            "{kind:?} must not teach batching independent tool calls"
        );
        assert!(
            !lowered.contains("issue them together as parallel tool calls"),
            "{kind:?} must not teach the dropped parallel-call wording"
        );
    }
}
