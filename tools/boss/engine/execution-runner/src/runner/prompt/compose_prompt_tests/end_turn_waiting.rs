//! Under the native policy, final assembled prompts carry no waiting guidance;
//! both legacy policies stay restorable behind the kill switches.

use super::{
    ExecutionPromptParams, chore_with_pr, compose_prompt_with_rules, revision_execution,
    revision_task_with_created_via, sample_ci_attempt, sample_conflict_attempt,
};
use crate::driver::checkleft_preamble_sentence_for_options;
use crate::turn_end_wording::restore_in_turn_polling;
use crate::work::{CiRemediation, WorkItem};

const PR: &str = "https://github.com/org/repo/pull/77";

/// Wording that tells a worker how to wait. The native policy removes all of it.
const WAITING_GUIDANCE: &[&str] = &[
    "propose wait --reason",
    "end your turn",
    "ending the turn",
    "next prompted",
    "Never keep a turn open",
    "inside your turn",
    "behind `propose wait`",
    "keep polling a still-running command",
    "If you are waiting on a long-running job",
    "--watch",
];

/// The native render of `prompt`, checked for leftover waiting guidance.
/// Claude's `run_in_background` directive names that driver's own completion
/// callback and is kept as written, so it is set aside before the check.
fn assert_native_wait(label: &str, prompt: &str) -> String {
    let options = crate::driver::LaunchOptions::default();
    let rendered = crate::turn_end_wording::apply(prompt, &options);
    let claude_bg = format!(
        "{} Then end your turn.",
        crate::prompt_fragments::background_wait_declaration(boss_engine_worker_bin::WORKER_BOSS_INVOCATION)
    );
    let checked = rendered.replace(&claude_bg, "");
    for phrase in WAITING_GUIDANCE {
        assert!(!checked.contains(phrase), "{label}: still says {phrase:?}:\n{checked}");
    }
    // Removal leaves no doubled spaces behind.
    assert!(
        rendered.matches(".  ").count() <= prompt.matches(".  ").count(),
        "{label}: {rendered}"
    );
    // Off restores the legacy text; the older switch never overrides native.
    let old = crate::driver::LaunchOptions::builder()
        .disable_native_command_waiting(true)
        .build();
    assert_eq!(crate::turn_end_wording::apply(prompt, &old), prompt);
    let restore = crate::driver::LaunchOptions::builder()
        .restore_in_turn_polling(true)
        .build();
    assert_eq!(crate::turn_end_wording::apply(prompt, &restore), rendered);
    rendered
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(dir.path().join(".buildkite")).unwrap();
    std::fs::write(dir.path().join("CHECKS.yaml"), "checks: []\n").unwrap();
    dir
}

fn ci_fix_prompt(attempt: &CiRemediation) -> String {
    ci_fix_prompt_with(attempt, compose_prompt_with_rules)
}

fn ci_fix_prompt_with(attempt: &CiRemediation, compose: fn(ExecutionPromptParams<'_>) -> String) -> String {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    compose(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution(PR))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(attempt)
            // A main-red resume is a CI fix that still rebases first.
            .main_red_resume(true)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    )
}

fn revision_prompt(work_item: &WorkItem, ci_as_checkleft: bool, buildkite: bool) -> String {
    revision_prompt_with(work_item, ci_as_checkleft, buildkite, compose_prompt_with_rules)
}

fn revision_prompt_with(
    work_item: &WorkItem,
    ci_as_checkleft: bool,
    buildkite: bool,
    compose: fn(ExecutionPromptParams<'_>) -> String,
) -> String {
    let dir = workspace();
    if !buildkite {
        std::fs::remove_dir(dir.path().join(".buildkite")).unwrap();
    }
    let conflict = sample_conflict_attempt();
    let templates = crate::pr_template::PrTemplateSet::default();
    let execution = revision_execution(PR);
    let is_conflict = matches!(work_item, WorkItem::Task(task) | WorkItem::Chore(task)
        if task.created_via.starts_with("merge-conflict:"));
    let builder = ExecutionPromptParams::builder()
        .review_signal_checks(|_| &[])
        .execution(&execution)
        .work_item(work_item)
        .workspace_path(dir.path())
        .bazel_workspace(true)
        .pr_template_set(&templates)
        .run_done_proposals_seam_enabled(true)
        .ci_as_checkleft(ci_as_checkleft);
    compose(if is_conflict {
        builder.conflict_attempt(&conflict).build()
    } else {
        builder.build()
    })
}

#[test]
fn a_queue_ci_fix_waits_for_head_ci_behind_a_declared_wait() {
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some("merge_queue_rebounce".into());
    let prompt = ci_fix_prompt(&attempt);
    let native = assert_native_wait("queue CI fix", &prompt);
    assert!(
        native.contains("then run the delivery command below; the engine verifies the jobs itself."),
        "{native}"
    );
    assert!(native.contains("If main advances, rebase and push again."), "{native}");
    assert!(
        prompt.contains("propose wait --reason \"CI on the pushed head\""),
        "{prompt}"
    );
    assert!(prompt.contains("the engine verifies the jobs itself"), "{prompt}");
    assert!(
        !prompt.contains("wait for every captured failed Buildkite job"),
        "{prompt}"
    );

    let restored = restore_in_turn_polling(&prompt);
    assert!(
        restored.contains("and wait for every captured failed Buildkite job to pass on that exact head."),
        "{restored}"
    );
    assert!(
        restored.contains("If main advances, rebase, push and wait again."),
        "{restored}"
    );
}

#[test]
fn a_ci_fix_rebase_waits_for_the_rerun_behind_a_declared_wait() {
    let prompt = ci_fix_prompt(&sample_ci_attempt());
    let native = assert_native_wait("CI fix rebase route", &prompt);
    assert!(
        native.contains("Publish the rebased head and follow the re-run with `\"$BOSS_BIN\" pr checks --wait`"),
        "{native}"
    );
    assert!(prompt.contains("propose wait --reason \"CI re-run\""), "{prompt}");

    let restored = restore_in_turn_polling(&prompt);
    assert!(
        restored.contains("(`\"$BOSS_BIN\" pr checks --wait --timeout 2h`; the command registers the wait and follows the latest pushed head)"),
        "{restored}"
    );
    assert!(
        restored.contains("so actually wait for the shared CI check command to finish."),
        "{restored}"
    );
}

#[test]
fn conflict_and_review_revisions_carry_no_native_waiting_guidance() {
    let conflict = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    let review = chore_with_pr(PR);
    for (label, work_item) in [("conflict", &conflict), ("review", &review)] {
        // CI as build and checkleft gate, CI as build gate only, and CI as
        // checkleft gate only.
        for (ci_as_checkleft, buildkite) in [(true, true), (false, true), (true, false)] {
            let label = format!("{label} revision (checkleft={ci_as_checkleft}, buildkite={buildkite})");
            let prompt = revision_prompt(work_item, ci_as_checkleft, buildkite);
            let native = assert_native_wait(&label, &prompt);
            if buildkite {
                assert!(
                    native
                        .contains("Follow the required checks until they finish with `\"$BOSS_BIN\" pr checks --wait`"),
                    "{label}: {native}"
                );
                assert!(native.contains("and check CI again the same way."), "{label}: {native}");
                assert!(prompt.contains("seeing CI pass"), "{label}: {prompt}");
                let restored = restore_in_turn_polling(&prompt);
                assert!(restored.contains("from waiting on CI."), "{label}: {restored}");
                assert!(
                    restored.contains("then wait on the PR's CI as the"),
                    "{label}: {restored}"
                );
                assert!(restored.contains("and wait again."), "{label}: {restored}");
            }
        }
    }
}

#[test]
fn the_checkleft_preamble_sends_the_ci_check_behind_a_declared_wait() {
    for pinned in [true, false] {
        let sentence = checkleft_preamble_sentence_for_options(pinned, true);
        let native = assert_native_wait("checkleft preamble", sentence);
        assert!(
            native.contains("Check CI after pushing with `\"$BOSS_BIN\" pr checks --wait`, and fix any checkleft"),
            "{native}"
        );
        assert!(sentence.contains("behind `propose wait`"), "{sentence}");
        let restored = restore_in_turn_polling(sentence);
        assert!(
            restored.contains("Wait for CI after pushing and fix any checkleft"),
            "{restored}"
        );
    }
}

#[test]
fn generated_rules_drop_waiting_guidance_and_preserve_first_stop_runs() {
    use crate::driver::{AgentDriver, CodexDriver, LaunchOptions};
    use crate::worker_setup::{WorkerKind, WorkerSetupInput, render_claude_md};
    for kind in [
        WorkerKind::Standard,
        WorkerKind::Reviewer,
        WorkerKind::Triage,
        WorkerKind::ReviewGuide,
        WorkerKind::AnswerAgent,
    ] {
        for skip_checkleft in [false, true] {
            let options = LaunchOptions::builder()
                .skip_prepush_checkleft_gate(skip_checkleft)
                .build();
            let input = WorkerSetupInput::builder()
                .run_id("native-wait-rules")
                .lease_id("lease")
                .workspace_path(std::path::PathBuf::from("/tmp/workspace"))
                .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
                .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
                .execution_kind("chore_implementation")
                .worker_kind(kind.clone())
                .build();
            let preamble = CodexDriver::default().agent_rules_preamble_with_options(true, &options);
            let rules = render_claude_md(&input, &preamble, ".codex");
            // First-stop roles use their own rules instead of the driver's
            // Standard preamble. Preserve that contract byte for byte.
            if kind != WorkerKind::Standard {
                assert_eq!(crate::turn_end_wording::apply(&rules, &options), rules);
                continue;
            }
            let rules = assert_native_wait("generated Codex rules", &rules);
            assert!(rules.contains("without the real `exit_code`"), "{rules}");
            assert!(!rules.contains("write_stdin"), "{rules}");
        }
    }
}

#[test]
fn native_policy_preserves_claudes_background_completion_mechanism() {
    let prompt = super::super::tool_use::long_command_directive();
    let native = crate::turn_end_wording::apply(&prompt, &crate::driver::LaunchOptions::default());
    assert_eq!(native, prompt);
}

#[test]
fn bazel_prepush_gate_drops_its_waiting_sentences() {
    let prompt = super::super::bazel_prepush_gate_text(true);
    let rendered = assert_native_wait("Bazel pre-push gate", &prompt);
    assert!(!rendered.contains("FOREGROUND"), "{rendered}");
    assert!(
        rendered.contains("\nFollow the \"Long-running build and test commands\" section in the worker rules (no shell `timeout`; inspect only this invocation's logs)."),
        "{rendered}"
    );
}

#[test]
fn native_policy_strips_still_running_instead_from_non_standard_run_done() {
    let prompt = format!(
        "Separately, a shell-timeout of `bazel` or `checkleft run` is not a reason to rerun the same command under the same cap — {still}, and do not wrap those commands in `timeout`.",
        still = crate::turn_end_wording::STILL_RUNNING_INSTEAD,
    );
    let native = assert_native_wait("still-running instead", &prompt);
    assert!(
        native.contains(
            "not a reason to rerun the same command under the same cap, and do not wrap those commands in `timeout`."
        ),
        "{native}"
    );
    let restored = restore_in_turn_polling(&prompt);
    assert!(
        restored.contains("keep polling a still-running command instead"),
        "{restored}"
    );
}

#[test]
fn the_wait_protocol_section_is_removed() {
    let prompt = format!(
        "before{}after",
        super::super::tool_use::worker_wait_protocol_directive()
    );
    assert_eq!(assert_native_wait("wait protocol", &prompt), "beforeafter");
}

/// Each prompt below isolates one text that asks for CI to be followed, so a
/// neighbouring text naming the shared command cannot hide one that does not.
#[test]
fn every_driver_is_told_to_follow_ci_with_the_shared_command() {
    use crate::driver::{DriverRegistry, LaunchOptions};
    use crate::worker_setup::{WorkerKind, WorkerSetupInput, render_claude_md};

    let review = chore_with_pr(PR);
    let mut queue = sample_ci_attempt();
    queue.failure_kind = Some("merge_queue_rebounce".into());
    let brief = super::super::compose_execution_prompt;
    let briefs = [
        ("CI as build", revision_prompt_with(&review, false, true, brief)),
        (
            "CI as build and checkleft",
            revision_prompt_with(&review, true, true, brief),
        ),
        ("CI as checkleft", super::super::ci_as_checkleft::gate_text(true)),
        ("CI re-run", ci_fix_prompt_with(&sample_ci_attempt(), brief)),
        ("merge-queue repair", ci_fix_prompt_with(&queue, brief)),
    ];

    let options = LaunchOptions::default();
    let input = WorkerSetupInput::builder()
        .run_id("shared-ci-wait")
        .lease_id("lease")
        .workspace_path(std::path::PathBuf::from("/tmp/workspace"))
        .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
        .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
        .execution_kind("chore_implementation")
        .worker_kind(WorkerKind::Standard)
        .build();
    let registry = DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.get(slug).unwrap();
        let preamble = driver.agent_rules_preamble_with_options(true, &options);
        let rules = render_claude_md(&input, &preamble, ".claude");
        // The CI-checking sentence only exists when the pre-push gate is off.
        let skip_gate = LaunchOptions::builder().skip_prepush_checkleft_gate(true).build();
        let ci_preamble =
            crate::turn_end_wording::apply(&driver.agent_rules_preamble_with_options(true, &skip_gate), &skip_gate);
        assert!(
            ci_preamble.contains("Check CI after pushing with `\"$BOSS_BIN\" pr checks --wait`"),
            "{slug}: {ci_preamble}"
        );
        let texts = briefs
            .iter()
            .map(|(label, text)| (*label, text.as_str()))
            .chain([("rules file", rules.as_str())]);
        for (label, text) in texts {
            let rendered = crate::turn_end_wording::apply(text, &options);
            assert!(
                rendered.contains("\"$BOSS_BIN\" pr checks --wait"),
                "{slug}, {label}: does not name the shared command:\n{rendered}"
            );
        }
    }
}
