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
                            .worker_signal_proposals_seam_enabled(seam)
                            .deferred_scope_proposals_seam_enabled(seam)
                            .followup_proposals_seam_enabled(seam)
                            .run_done_proposals_seam_enabled(true)
                            .slim_worker_brief(slim)
                            .build(),
                    );
                    let rendered = format!("{}\n{prompt}", driver.agent_rules_preamble(true));
                    for required in [
                        "propose blocked --reason",
                        "propose done --outcome blocked",
                        "If another `propose` call is refused",
                        "exit code",
                        "error output",
                    ] {
                        assert!(
                            rendered.contains(required),
                            "{slug} {:?}: missing {required}",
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
