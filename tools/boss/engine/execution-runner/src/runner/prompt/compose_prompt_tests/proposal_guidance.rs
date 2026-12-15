use super::*;
use crate::driver::DriverRegistry;

#[test]
fn every_driver_teaches_proposals_even_with_legacy_read_flags_off() {
    let registry = DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).unwrap();
        for seam in [false, true] {
            for slim in [false, true] {
                for kind in [
                    ExecutionKind::ChoreImplementation,
                    ExecutionKind::TaskImplementation,
                    ExecutionKind::RevisionImplementation,
                    ExecutionKind::ConflictResolution,
                    ExecutionKind::CiRemediation,
                ] {
                    let mut execution = base_execution();
                    execution.kind = kind;
                    execution.driver = Some(slug.to_owned());
                    let work_item = if matches!(
                        execution.kind,
                        ExecutionKind::RevisionImplementation
                            | ExecutionKind::ConflictResolution
                            | ExecutionKind::CiRemediation
                    ) {
                        chore_with_pr("https://github.com/org/repo/pull/42")
                    } else {
                        chore_without_pr()
                    };
                    let attempt = sample_ci_attempt();
                    let prompt = compose_execution_prompt(
                        ExecutionPromptParams::builder()
                            .review_signal_checks(|_| &[])
                            .execution(&execution)
                            .work_item(&work_item)
                            .workspace_path(std::path::Path::new("/tmp/workspace"))
                            .ci_attempt(&attempt)
                            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                            .run_done_proposals_seam_enabled(seam)
                            .slim_worker_brief(slim)
                            .build(),
                    );
                    let rendered = format!("{}\n{prompt}", driver.agent_rules_preamble(true));
                    // With the run-done seam off a declaration does not end the
                    // run, so no text may offer it as the blocked exit.
                    let (exit, absent): (&str, &[&str]) = if seam {
                        ("propose done --outcome blocked", &[])
                    } else {
                        (
                            "call `\"$BOSS_BIN\" propose blocked --reason",
                            &["propose done --outcome blocked", "releases its slot"],
                        )
                    };
                    for required in [
                        exit,
                        "propose blocked --reason",
                        "If another `propose` call is refused",
                        "exit code",
                        "error output",
                    ] {
                        assert!(
                            rendered.contains(required),
                            "{slug} {:?} seam={seam}: missing {required}",
                            execution.kind
                        );
                    }
                    for claim in absent {
                        assert!(
                            !rendered.contains(claim),
                            "{slug} {:?} seam={seam}: claims {claim}",
                            execution.kind
                        );
                    }
                    for marker in [
                        "[blocked]",
                        "[effort-escalation]",
                        "[deferred-scope]",
                        "FOLLOWUPS:",
                        "emit a blocked marker",
                    ] {
                        assert!(
                            !rendered.contains(marker),
                            "{slug} {:?}: teaches {marker}",
                            execution.kind
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn shared_proposal_preamble_appears_once_without_per_seam_duplication() {
    for kind in [
        ExecutionKind::ChoreImplementation,
        ExecutionKind::TaskImplementation,
        ExecutionKind::RevisionImplementation,
        ExecutionKind::ConflictResolution,
        ExecutionKind::CiRemediation,
    ] {
        let mut execution = base_execution();
        execution.kind = kind;
        let work_item = if matches!(
            execution.kind,
            ExecutionKind::RevisionImplementation | ExecutionKind::ConflictResolution | ExecutionKind::CiRemediation
        ) {
            chore_with_pr("https://github.com/org/repo/pull/42")
        } else {
            chore_without_pr()
        };
        let attempt = sample_ci_attempt();
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&work_item)
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .ci_attempt(&attempt)
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .run_done_proposals_seam_enabled(true)
                .build(),
        );
        assert_eq!(
            prompt.matches("## Proposals (").count(),
            1,
            "{:?} must emit the shared proposal preamble exactly once",
            execution.kind,
        );
        for required in [
            "propose <kind> --help",
            "propose --list",
            "synchronous, validated immediately, and idempotent",
            "fix the arguments and retry in-run",
            "exact transport failure",
        ] {
            assert!(
                prompt.contains(required),
                "{:?} shared proposal preamble missing `{required}`",
                execution.kind,
            );
        }
        assert!(
            prompt.matches("Inspect every call's exit code").count() == 1,
            "{:?} must state exit-code inspection once",
            execution.kind,
        );
    }
}

#[test]
fn generic_triage_proposal_guidance_uses_automation_seam_not_run_done_seam() {
    let mut execution = base_execution();
    execution.kind = ExecutionKind::AutomationTriage;
    let work_item = chore_without_pr();
    let templates = crate::pr_template::PrTemplateSet::default();
    for automation_seam in [false, true] {
        for run_done_seam in [false, true] {
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&work_item)
                    .workspace_path(std::path::Path::new("/tmp/workspace"))
                    .pr_template_set(&templates)
                    .automation_outcome_proposals_seam_enabled(automation_seam)
                    .run_done_proposals_seam_enabled(run_done_seam)
                    .build(),
            );
            assert_eq!(prompt.matches("## Proposals (").count(), usize::from(automation_seam));
        }
    }
}
