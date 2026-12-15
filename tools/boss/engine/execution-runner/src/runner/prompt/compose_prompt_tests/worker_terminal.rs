use super::*;
use crate::driver::DriverRegistry;
use crate::worker_setup::{WorkerSetupInput, WorkerTerminalProtocol, render_claude_md};

#[test]
fn registered_driver_prompts_and_rules_share_the_terminal_protocol() {
    let ws = bazel_workspace();
    let registry = DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).unwrap();
        let mut task_execution = base_execution();
        task_execution.kind = ExecutionKind::TaskImplementation;
        let mut design_execution = base_execution();
        design_execution.kind = ExecutionKind::ProjectDesign;
        for (execution, item) in [
            (task_execution, chore_without_pr()),
            (
                revision_execution("https://github.com/org/repo/pull/42"),
                chore_with_pr("https://github.com/org/repo/pull/42"),
            ),
            (design_execution, design_task()),
        ] {
            let kind = execution.kind.clone();
            for slim in [false, true] {
                for protocol in [WorkerTerminalProtocol::Legacy, WorkerTerminalProtocol::Normal] {
                    let input = WorkerSetupInput::builder()
                        .run_id(&execution.id)
                        .lease_id("lease-terminal")
                        .workspace_path(ws.path().to_path_buf())
                        .events_socket_path(ws.path().join("events.sock"))
                        .boss_event_path(ws.path().join("boss-event"))
                        .execution_kind(kind.as_str())
                        .worker_terminal_protocol(protocol)
                        .slim_worker_brief(slim)
                        .build();
                    let preamble = driver.agent_rules_preamble(true);
                    let rules = render_claude_md(&input, &preamble, driver.descriptor().config_dir);
                    let prompt = compose_execution_prompt(
                        ExecutionPromptParams::builder()
                            .review_signal_checks(|_| &[])
                            .execution(&execution)
                            .work_item(&item)
                            .workspace_path(ws.path())
                            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                            .worker_terminal_protocol(protocol)
                            .slim_worker_brief(slim)
                            .build(),
                    );
                    assert!(rules.contains(&preamble), "{slug}");
                    if kind == ExecutionKind::RevisionImplementation {
                        assert!(
                            prompt.contains("The parent PR is #42 at https://github.com/org/repo/pull/42."),
                            "{slug} slim={slim} protocol={protocol:?}"
                        );
                        if protocol == WorkerTerminalProtocol::Legacy {
                            assert!(
                                prompt.contains("Final-response PR URL: https://github.com/org/repo/pull/42"),
                                "{slug} slim={slim}"
                            );
                            assert!(
                                prompt.contains(
                                    "The driver-resolved boundary after that response is the completion handshake."
                                ),
                                "{slug} slim={slim}"
                            );
                        }
                    }
                    for text in [&rules, &prompt] {
                        if protocol == WorkerTerminalProtocol::Normal {
                            let fragment = protocol.directive(boss_engine_worker_bin::WORKER_BOSS_INVOCATION);
                            assert_eq!(text.matches(&fragment).count(), 1, "{slug} {kind:?} slim={slim}");
                            assert!(!text.contains("PR creation is your terminal act"));
                            assert!(!text.contains("$BOSS_PR_URL_OUTPUT"));
                            assert!(!text.contains("Print the PR URL on its own line"));
                            assert!(!text.contains("Final-response PR URL:"));
                            assert!(!text.contains("The driver-resolved boundary"));
                            let verify = text.find("Verify with `gh pr view <PR URL> --json headRefOid").unwrap();
                            let report = text.find("propose pr-created --url <PR URL>").unwrap();
                            assert!(verify < report);
                            assert!(text[report..].contains("Observe acceptance before continuing"));
                            assert!(text[report..].contains("propose done --outcome delivered"));
                        } else {
                            assert!(!text.contains("## Worker completion protocol"));
                            assert!(!text.contains("propose pr-created --url <PR URL>"));
                        }
                    }
                    if slug == "codex" {
                        assert!(rules.contains("write_stdin"));
                        assert!(rules.contains("exit_code"));
                    }
                }
            }
        }
    }
}

#[test]
fn specialized_output_channels_are_unchanged_by_terminal_selection() {
    let ws = bazel_workspace();
    for kind in [ExecutionKind::PrReview, ExecutionKind::AutomationTriage] {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let item = chore_without_pr();
        let render = |protocol| {
            compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&item)
                    .workspace_path(ws.path())
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .worker_terminal_protocol(protocol)
                    .build(),
            )
        };
        assert_eq!(
            render(WorkerTerminalProtocol::Legacy),
            render(WorkerTerminalProtocol::Normal)
        );
        let registry = DriverRegistry::default();
        for slug in registry.slugs() {
            let driver = registry.require(slug).unwrap();
            let mut input = WorkerSetupInput::builder()
                .run_id(&execution.id)
                .lease_id("specialized")
                .workspace_path(ws.path().to_path_buf())
                .events_socket_path(ws.path().join("events.sock"))
                .boss_event_path(ws.path().join("boss-event"))
                .execution_kind(kind.as_str())
                .worker_kind(worker_kind_for_execution(&kind))
                .build();
            let preamble = driver.agent_rules_preamble(true);
            let legacy = render_claude_md(&input, &preamble, driver.descriptor().config_dir);
            input.worker_terminal_protocol = WorkerTerminalProtocol::Normal;
            assert_eq!(
                legacy,
                render_claude_md(&input, &preamble, driver.descriptor().config_dir)
            );
        }
    }
}
