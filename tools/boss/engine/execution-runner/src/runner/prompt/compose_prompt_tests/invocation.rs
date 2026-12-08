//! Shape-based coverage that worker prompts never instruct a bare `boss` /
//! `cube` PATH lookup. Split out of `compose_prompt_tests.rs` so that file
//! stays under the `file/size` cap.

use super::{
    ExecutionPromptParams, base_execution, bazel_workspace, chore_with_pr, chore_without_pr, compose_execution_prompt,
    design_task, revision_execution, revision_task_with_created_via, sample_conflict_attempt,
};
use boss_protocol::ExecutionKind;

#[test]
fn design_workers_receive_ci_classification_once_with_either_completion_channel() {
    use crate::driver::{AgentDriver, ClaudeDriver};
    use crate::worker_setup::{WorkerSetupInput, render_claude_md, worker_kind_for_execution};
    for postmortem in [false, true] {
        for seam in [false, true] {
            let mut execution = base_execution();
            execution.kind = ExecutionKind::ProjectDesign;
            let mut item = design_task();
            if postmortem {
                let crate::work::WorkItem::Task(task) = &mut item else {
                    panic!("expected design task")
                };
                task.kind = boss_protocol::TaskKind::DesignPostmortem;
            }
            let input = WorkerSetupInput::builder()
                .run_id(execution.id.clone())
                .lease_id("lease-design")
                .workspace_path(std::path::PathBuf::from("/tmp/workspace"))
                .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
                .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
                .execution_kind(execution.kind.as_str())
                .worker_kind(worker_kind_for_execution(&execution.kind))
                .run_done_proposals_seam_enabled(seam)
                .build();
            let rules = render_claude_md(&input, &ClaudeDriver.agent_rules_preamble(true), ".claude");
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&item)
                    .workspace_path(&input.workspace_path)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .run_done_proposals_seam_enabled(seam)
                    .build(),
            );
            let assembled = format!("{rules}\n{prompt}");
            for instruction in [
                "Classify a CI failure by cause, then act",
                "Caused by your change: fix it",
                "Unrelated to your change AND trivial",
                "Unrelated AND not trivial",
                "which category you judged the failure into",
            ] {
                assert_eq!(assembled.matches(instruction).count(), 1, "{instruction}");
            }
            assert!(!assembled.contains("task prompt’s CI-failure rules"));
        }
    }
}

/// Reject backtick-wrapped `boss ` / `cube ` invocations. The PreToolUse
/// launch guard blocks on the first token, so any remaining verb (not just
/// `propose` / `pr`) wastes a round trip. Shape-based so a new verb cannot
/// slip through the way `boss project set-design-doc` did.
fn assert_no_bare_path_binary_invocations(prompt: &str, label: &str) {
    for prefix in ["`boss ", "`cube "] {
        assert!(
            !prompt.contains(prefix),
            "{label}: prompt must not instruct workers to invoke a bare-path binary ({prefix}):\n{prompt}",
        );
    }
}

fn parent_project_without_design_doc() -> crate::work::Project {
    crate::work::Project::builder()
        .id("proj-1")
        .product_id("prod-1")
        .name("My Project")
        .description("")
        .goal("")
        .status(crate::work::ProjectStatus::Active)
        .slug("my-project")
        .created_at("2026-05-15T00:00:00Z")
        .updated_at("2026-05-15T00:00:00Z")
        .build()
}

#[test]
fn rendered_prompt_uses_engine_owned_binary_invocations() {
    let parent_project = parent_project_without_design_doc();
    assert!(
        parent_project.design_doc_path.is_none(),
        "fixture must omit design_doc_path so the set-design-doc instruction is rendered",
    );

    let mut design_exec = base_execution();
    design_exec.kind = ExecutionKind::ProjectDesign;
    let design_item = design_task();
    let existing_pr = chore_with_pr("https://github.com/org/repo/pull/42");
    let conflict_item = revision_task_with_created_via(
        Some("https://github.com/org/repo/pull/77"),
        "merge-conflict:crz_frag_01",
    );
    let conflict_attempt = sample_conflict_attempt();

    let chore_prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let design_prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&design_exec)
            .work_item(&design_item)
            .parent_project(&parent_project)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let existing_pr_prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&existing_pr)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let conflict_prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&conflict_item)
            .conflict_attempt(&conflict_attempt)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );

    assert!(
        chore_prompt.contains("`\"$BOSS_BIN\" propose done"),
        "run-done command must use the engine-owned boss binary:\n{chore_prompt}",
    );
    assert!(
        chore_prompt.contains("`\"$BOSS_BIN\" propose blocked"),
        "blocked command must use the engine-owned boss binary:\n{chore_prompt}",
    );
    assert!(
        chore_prompt.contains("`\"$CUBE_BIN\" pr create` / `\"$CUBE_BIN\" pr update`"),
        "terminal-push command must use the engine-owned cube binary:\n{chore_prompt}",
    );

    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    assert!(
        design_prompt.contains(&format!("`{boss} project set-design-doc")),
        "design prompt with no design_doc_path must teach the engine-owned set-design-doc invocation:\n{design_prompt}",
    );
    assert!(
        existing_pr_prompt.contains("## RESUME EXISTING PR"),
        "existing-PR variant must include the resume block:\n{existing_pr_prompt}",
    );
    assert!(
        conflict_prompt.contains("## Conflict resolution context"),
        "conflict-resolution variant must include the conflict fragment:\n{conflict_prompt}",
    );

    for (label, prompt) in [
        ("chore without PR", chore_prompt.as_str()),
        ("design without design_doc_path", design_prompt.as_str()),
        ("existing PR URL", existing_pr_prompt.as_str()),
        ("conflict-resolution revision", conflict_prompt.as_str()),
    ] {
        assert_no_bare_path_binary_invocations(prompt, label);
    }
}

/// `run_done_proposals_seam` and `worker_signal_proposals_seam` are independently
/// defaulted off. Enabling only the former must still teach `propose done`,
/// but must not teach `propose blocked` — that verb is the latter flag's job.
/// The legacy `[blocked]` marker is Stop-boundary-only and cannot record a
/// blocker emitted immediately before the terminal `propose done` call, so
/// this mixed-flag path preserves the reason on `--summary` instead.
#[test]
fn run_done_seam_on_worker_signal_seam_off_teaches_summary_not_blocked_verb() {
    let ws = bazel_workspace();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(ws.path())
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("## Declaring your run finished"),
        "run_done seam on: must still teach the terminal declaration:\n{prompt}",
    );
    assert!(
        prompt.contains("`\"$BOSS_BIN\" propose done"),
        "run_done seam on: must teach the propose done verb:\n{prompt}",
    );
    assert!(
        !prompt.contains("propose blocked"),
        "worker_signal seam off: run_done directive must not teach propose blocked:\n{prompt}",
    );
    assert!(
        !prompt.contains("a `[blocked] reason=\"...\"` marker alone records"),
        "worker_signal seam off: must not claim the marker records synchronously:\n{prompt}",
    );
    assert!(
        !prompt.contains("Emit a `[blocked] reason=\"...\"` marker alongside it"),
        "worker_signal seam off: must not instruct emitting the marker immediately before propose done:\n{prompt}",
    );
    assert!(
        prompt.contains("Put the blocker reason in this call's `--summary`"),
        "worker_signal seam off: blocked outcome must preserve the reason on propose done --summary:\n{prompt}",
    );
    assert!(prompt.contains(
        "--question \"Approve switching the retry to exponential backoff?\" --answer-type yes-no --explanation-file /tmp/explanation.txt"
    ));
    assert!(
        prompt.contains(
            "Before asking, check the task description for recorded approval of the requested action or an `## Recorded answer` section."
        )
    );
    assert!(
        prompt.contains(
            "--answer-type multiple-choice --choices \"Gradual\" \"All at once\" --dispositions resume resume"
        )
    );
    assert!(prompt.contains("your next run's task description ends with a `## Recorded answer` section"));
    assert!(prompt.contains("Follow the question-writing contract in the generated worker rules."));
    assert!(prompt.contains("Use the typed question flags on a blocked declaration"));
    assert!(prompt.contains("Both Yes and No must name an actionable path the engine or the next worker will take"));
    assert!(prompt.contains("\"No = remain blocked\" is not a real choice"));
    assert!(
        prompt.contains("--summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name"),
        "blocked guidance must teach the prerequisite-task question type:\n{prompt}",
    );
    assert!(prompt.contains("The description must stand alone"));
    assert!(prompt.contains("remains only the non-blocking path for nice-to-have work later"));
    assert!(
        prompt.contains("It asks Split / Bypass limit only when the change is still within 20% of the limit"),
        "file-count guidance must ask a bypass only for a near-limit clunky split:\n{prompt}",
    );
    assert!(
        prompt.contains("projected upper-bound file count of the single-PR change"),
        "file-count guidance must treat --file-count as a projected upper bound:\n{prompt}",
    );
    assert!(
        prompt.contains("exceed the `change/file-count` limit"),
        "prerequisite guidance must include the file-count split example:\n{prompt}",
    );
    assert!(
        prompt.contains("--file-count <n> --file-count-limit <limit>"),
        "file-count guidance must teach the over-limit split flags:\n{prompt}",
    );
    assert!(
        prompt.contains("--split-clunky-reason") && prompt.contains("Why no split:"),
        "file-count guidance must teach the clunky-split flag and the no-split channel:\n{prompt}",
    );
    assert!(
        prompt.contains("Never apply a file-count bypass without the recorded authorization"),
        "file-count guidance must forbid applying the bypass without approval:\n{prompt}",
    );
    assert!(
        prompt.contains(
            "Do not file a plain blocker, a plain yes/no question or `followup-task` for an over-limit change."
        ),
        "file-count guidance must rule out the wrong routes for a split:\n{prompt}",
    );
    assert!(
        prompt.contains("the marker is Stop-boundary-only"),
        "worker_signal seam off: must describe the marker as Stop-boundary-only:\n{prompt}",
    );
    assert!(
        prompt.contains(
            "a `[blocked] reason=\"...\"` marker is parsed only at the Stop boundary (when the turn \
             ends without a terminal `propose done`) and records"
        ),
        "worker_signal seam off: while-continuing must teach Stop-boundary-only marker parsing:\n{prompt}",
    );
}

#[test]
fn run_done_directive_omits_question_contract_for_non_standard_kinds() {
    for kind in [
        ExecutionKind::PrReview,
        ExecutionKind::AutomationTriage,
        ExecutionKind::AnswerAgent,
        ExecutionKind::PrReviewGuide,
    ] {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&chore_without_pr())
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .run_done_proposals_seam_enabled(true)
                .build(),
        );
        assert!(
            prompt.contains("## Declaring your run finished"),
            "{kind:?} fallback still teaches propose done:\n{prompt}",
        );
        assert!(
            !prompt.contains("Follow the question-writing contract in the generated worker rules."),
            "{kind:?} fallback must not point at a Standard-only rules section:\n{prompt}",
        );
        assert!(
            !prompt.contains("--question"),
            "{kind:?} fallback must not teach question flags it cannot file:\n{prompt}",
        );
        assert!(
            !prompt.contains("waiting-prerequisites"),
            "{kind:?} fallback must not teach an outcome the engine refuses:\n{prompt}",
        );
    }
}

#[test]
fn run_done_directive_gates_waiting_prerequisites_by_execution_kind() {
    for (kind, allowed) in [
        (ExecutionKind::ChoreImplementation, true),
        (ExecutionKind::TaskImplementation, true),
        (ExecutionKind::InvestigationImplementation, true),
        (ExecutionKind::RevisionImplementation, true),
        (ExecutionKind::ProductDesign, false),
        (ExecutionKind::ProjectDesign, false),
        (ExecutionKind::ConflictResolution, false),
        (ExecutionKind::CiRemediation, false),
    ] {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&chore_without_pr())
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .run_done_proposals_seam_enabled(true)
                .build(),
        );
        assert_eq!(
            prompt.contains("waiting-prerequisites"),
            allowed,
            "{kind:?} waiting-prerequisites expected={allowed}:\n{prompt}"
        );
        if allowed {
            assert!(
                prompt.contains("`delivered`, `blocked`, or `waiting-prerequisites`"),
                "{kind:?} must teach that waiting-prerequisites ends the run:\n{prompt}"
            );
            assert!(
                prompt.contains("`--outcome waiting-prerequisites` ends the"),
                "{kind:?} must teach that waiting-prerequisites releases the slot:\n{prompt}"
            );
        }
    }
}

#[test]
fn run_done_seam_on_worker_signal_seam_on_teaches_propose_blocked() {
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("`\"$BOSS_BIN\" propose blocked --reason \"...\"` alone records"),
        "both seams on: run_done directive must teach propose blocked for the while-continuing case:\n{prompt}",
    );
    assert!(
        !prompt.contains("a `[blocked] reason=\"...\"` marker alone records"),
        "both seams on: run_done directive must not fall back to the marker as the primary channel:\n{prompt}",
    );
}

#[test]
fn both_seams_on_forbid_companion_propose_blocked_for_typed_questions() {
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("unless the declaration carries a question as described below"),
        "the companion propose blocked instruction must exempt question-bearing declarations:\n{prompt}",
    );
    assert!(
        prompt.contains(
            "A declaration that carries a question is its own blocker record: do NOT also file \
             `\"$BOSS_BIN\" propose blocked`"
        ),
        "the question paragraph must forbid a companion propose blocked:\n{prompt}",
    );
}

/// When `run_done_proposals_seam` is on, the Bazel pre-push gate itself must
/// override its absolute "do not push red code" stop with the evidence-gated
/// unattributable-failure exception — not leave that exception only in the
/// later run-done section about which terminal outcome to declare.
#[test]
fn bazel_prepush_gate_allows_evidenced_unattributable_push_when_run_done_seam_on() {
    let ws = bazel_workspace();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(ws.path())
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let gate = prompt
        .split("## Declaring your run finished")
        .next()
        .expect("run_done section must follow the gate");
    assert!(
        gate.contains("## Pre-push build gate (Bazel workspace)"),
        "chore on a Bazel workspace must still render the pre-push gate:\n{gate}",
    );
    assert!(
        gate.contains("evidence-backed exception allowing a still-red target to be pushed"),
        "run_done seam on: the gate must reference the canonical exception:\n{gate}",
    );
    assert!(
        gate.contains("unless a still-red target is evidence-backed as pre-existing or environmental"),
        "run_done seam on: the clean-finish bullet must name the exception, not stay absolute:\n{gate}",
    );
    assert!(
        !gate.contains("do NOT push red code and do NOT idle waiting on them"),
        "run_done seam on: the gate must not keep the absolute do-not-push-red-code stop:\n{gate}",
    );
    assert!(
        gate.contains("If the failure is attributable to your change and you cannot fix it, do NOT push red code"),
        "run_done seam on: attributable failures must still forbid the push:\n{gate}",
    );
    assert!(
        prompt.contains("You MAY push despite a still-red target, and declare `delivered`"),
        "run_done directive must also state the push is allowed, not only the terminal outcome:\n{prompt}",
    );
    assert!(
        gate.contains("Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`"),
        "run_done seam on: the gate must forbid wrapping Bazel/checkleft in a shell timeout:\n{gate}",
    );
    assert!(
        !gate.contains("timeout 1800"),
        "run_done seam on: the gate must not teach a 30-minute Bazel shell timeout:\n{gate}",
    );
}

#[test]
fn bazel_prepush_gate_keeps_absolute_stop_when_run_done_seam_off() {
    let ws = bazel_workspace();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(ws.path())
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(
        prompt.contains("do NOT push red code and do NOT idle waiting on them"),
        "run_done seam off: the gate must keep the absolute do-not-push-red-code stop:\n{prompt}",
    );
    assert!(
        !prompt.contains("You MAY push with a still-red, evidence-backed-unattributable target"),
        "run_done seam off: the gate must not teach the unattributable-push exception:\n{prompt}",
    );
    assert!(
        prompt
            .contains("Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`"),
        "run_done seam off: the gate must forbid wrapping Bazel/checkleft in a shell timeout:\n{prompt}",
    );
    assert!(
        !prompt.contains("timeout 1800"),
        "run_done seam off: the gate must not teach a 30-minute Bazel shell timeout:\n{prompt}",
    );
}

#[test]
fn revision_prepush_gate_allows_evidenced_unattributable_push_when_run_done_seam_on() {
    let ws = bazel_workspace();
    let work_item = revision_task_with_created_via(None, "operator");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(ws.path())
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let gate = prompt
        .split("## Declaring your run finished")
        .next()
        .expect("run_done section must follow the revision gate");
    assert!(
        gate.contains("evidence-backed exception allowing a still-red target to be pushed"),
        "run_done seam on: the revision gate must reference the canonical exception:\n{gate}",
    );
    assert!(
        !prompt.contains("propose blocked"),
        "worker_signal seam off: revision run_done text must not teach propose blocked:\n{prompt}",
    );
}

/// Conflict-resolution revisions use `bazel_conflict_resolution_gate_text`,
/// which never receives the unattributable-failure exception. With the
/// run_done seam on, that gate's absolute compile-or-do-not-push wording
/// must survive verbatim, and `run_done_directive` must not append the
/// generic MAY-push exception that would read as overriding it.
#[test]
fn conflict_revision_keeps_absolute_compile_stop_when_run_done_seam_on() {
    let ws = bazel_workspace();
    let work_item = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    let attempt = sample_conflict_attempt();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(ws.path())
            .conflict_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    let gate = prompt
        .split("## Declaring your run finished")
        .next()
        .expect("run_done section must follow the conflict gate");
    assert!(
        gate.contains("## Pre-push gate for conflict resolution (Bazel workspace)"),
        "conflict revision must still get the merge-correctness gate with run_done seam on:\n{gate}",
    );
    assert!(
        gate.contains("The merged code MUST COMPILE"),
        "run_done seam on: conflict gate must still require a clean build verbatim:\n{gate}",
    );
    assert!(
        gate.contains("Do not wrap `bazel build` in a shell `timeout`"),
        "conflict gate must not wrap the compile in a shell timeout:\n{gate}",
    );
    assert!(
        !gate.contains("timeout 1800"),
        "conflict gate must not teach a 30-minute Bazel shell timeout:\n{gate}",
    );
    assert!(
        gate.contains(
            "If `bazel build` or the affected-test run fails or times out, do NOT push. A successful build and a passing affected-test run are required before delivery."
        ),
        "run_done seam on: conflict gate's absolute do-NOT-push wording must be preserved verbatim:\n{gate}",
    );
    assert!(
        !gate.contains("evidence-backed exception allowing a still-red target to be pushed"),
        "run_done seam on: the conflict gate itself must not grow the unattributable-push exception:\n{gate}",
    );
    assert!(
        !prompt.contains("You MAY push despite a still-red target"),
        "run_done seam on: conflict run_done text must not authorize pushing a still-red compile:\n{prompt}",
    );
    assert!(
        !prompt.contains("including the pre-push Bazel gate"),
        "run_done seam on: conflict run_done text must not refer generically to the pre-push Bazel gate:\n{prompt}",
    );
    assert!(
        prompt.contains("The merge-correctness pre-push gate is not covered by any unattributable-failure exception."),
        "run_done seam on: conflict run_done text must explicitly except the merge-correctness gate:\n{prompt}",
    );
    assert!(
        prompt.contains("the merged code MUST COMPILE"),
        "run_done seam on: conflict run_done text must restate MUST COMPILE:\n{prompt}",
    );
    let run_done = prompt.split("## Declaring your run finished").nth(1).unwrap();
    assert!(
        run_done.contains("If `bazel build` fails or times out, do NOT push"),
        "conflict run_done text must prohibit pushing failed or timed-out builds:\n{run_done}",
    );
    assert!(
        run_done.contains("Only the full test suite is deferred to CI"),
        "conflict run_done text must limit CI deferral to tests:\n{run_done}",
    );
    assert!(
        !prompt.contains("Timeouts and the full test suite are not a precondition"),
        "conflict prompt must not exempt build timeouts from the compile gate:\n{prompt}",
    );
}

#[test]
fn implementation_brief_and_validation_exception_are_rendered_once() {
    let ws = bazel_workspace();
    for kind in [
        ExecutionKind::ChoreImplementation,
        ExecutionKind::RevisionImplementation,
    ] {
        let mut execution = base_execution();
        execution.kind = kind;
        execution.pr_url = Some("https://github.com/org/repo/pull/42".into());
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&chore_without_pr())
                .workspace_path(ws.path())
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .run_done_proposals_seam_enabled(true)
                .build(),
        );
        assert_eq!(prompt.matches("Description here.").count(), 1);
        assert!(prompt.contains("\n\nThe task you were assigned follows.\n\n## Task description\n\n- details:"));
        assert!(!prompt.contains("Respond with concise markdown"));
        assert!(!prompt.contains("## Validation"));
        assert!(!prompt.contains("## Open Questions"));
        assert!(!prompt.contains("Validation section"));
        assert!(!prompt.contains("What this revision should change"));
        assert_eq!(prompt.matches("two or three attempts maximum").count(), 1);
        assert_eq!(prompt.matches("**Hard constraint").count(), 1);
        assert!(prompt.contains("if attribution remains unresolved, the failure still stands"));
        assert!(prompt.contains("a base reproduction, a passing rerun/isolation run"));
        assert!(prompt.contains("recording the target, failure, attempts and evidence"));
        assert!(
            prompt.find("\n## Task description\n").unwrap() > prompt.find("## Declaring your run finished").unwrap()
        );
        assert!(!prompt.contains("Worked example"));
    }
}

#[test]
fn every_block_boundary_kind_emits_check_prohibition_once() {
    for kind in [
        ExecutionKind::TaskImplementation,
        ExecutionKind::ChoreImplementation,
        ExecutionKind::InvestigationImplementation,
        ExecutionKind::RevisionImplementation,
        ExecutionKind::ConflictResolution,
    ] {
        for enabled in [false, true] {
            let mut execution = base_execution();
            execution.kind = kind.clone();
            execution.pr_url = Some("https://github.com/org/repo/pull/42".into());
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&chore_without_pr())
                    .workspace_path(std::path::Path::new("/tmp/workspace"))
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .run_done_proposals_seam_enabled(enabled)
                    .build(),
            );
            assert_eq!(prompt.matches("**Hard constraint").count(), 1, "{kind:?}");
            assert!(prompt.contains("exclusions/allowlists"));
        }
    }
}

#[test]
fn revision_attempts_emit_check_prohibition_once() {
    let conflict = sample_conflict_attempt();
    let fix = super::sample_ci_attempt();
    let mut queue = fix.clone();
    queue.failure_kind = Some("trunk_queue_eviction".into());
    for enabled in [false, true] {
        for (conflict, ci) in [(Some(&conflict), None), (None, Some(&fix)), (None, Some(&queue))] {
            let execution = revision_execution("https://github.com/org/repo/pull/77");
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&chore_without_pr())
                    .workspace_path(std::path::Path::new("/tmp/workspace"))
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .maybe_conflict_attempt(conflict)
                    .maybe_ci_attempt(ci)
                    .run_done_proposals_seam_enabled(enabled)
                    .build(),
            );
            assert_eq!(prompt.matches("**Hard constraint").count(), 1);
        }
        let execution = super::ci_remediation_execution("https://github.com/org/repo/pull/77");
        let prompt = compose_execution_prompt(
            ExecutionPromptParams::builder()
                .review_signal_checks(|_| &[])
                .execution(&execution)
                .work_item(&chore_without_pr())
                .workspace_path(std::path::Path::new("/tmp/workspace"))
                .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                .ci_attempt(&queue)
                .run_done_proposals_seam_enabled(enabled)
                .build(),
        );
        assert_eq!(prompt.matches("**Hard constraint").count(), 1);
    }
}

#[test]
fn bazel_conflict_revision_requires_affected_tests_with_lockfile_carve_out() {
    let ws = bazel_workspace();
    let work_item = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    let attempt = sample_conflict_attempt();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(ws.path())
            .conflict_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    for needle in [
        "run the tests for the targets affected by the files that had conflicts",
        "rdeps(//..., set(<conflicted source files>))",
        "except attr(tags, \"requires-credentials\", //...)",
        "do NOT on their own select tests",
        "stop as blocked",
        "Do NOT run the full `bazel test //...` suite in this gate",
        "You MUST however run `bazel test` on the test targets affected by the conflicted source files",
    ] {
        assert!(
            prompt.contains(needle),
            "bazel conflict prompt missing `{needle}`:\n{prompt}"
        );
    }
    assert!(
        !prompt.contains("except attr(tags, \"manual\", //...)"),
        "bazel conflict prompt must not blanket-exclude credential-free manual targets:\n{prompt}",
    );
}

#[test]
fn non_conflict_bazel_prompt_has_no_affected_test_step() {
    let ws = bazel_workspace();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&base_execution())
            .work_item(&chore_without_pr())
            .workspace_path(ws.path())
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    );
    assert!(
        !prompt.contains("targets affected by the files that had conflicts"),
        "non-conflict prompt must not carry the conflict affected-test step:\n{prompt}",
    );
    assert!(
        prompt.contains("except attr(tags, \"requires-credentials\", //...)"),
        "ordinary Bazel pre-push gate must exclude credential-only live probes:\n{prompt}",
    );
    assert!(
        !prompt.contains("except attr(tags, \"manual\", //...)"),
        "ordinary Bazel pre-push gate must not blanket-exclude credential-free manual targets:\n{prompt}",
    );
}
