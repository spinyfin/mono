//! Final assembled prompts leave native waiting and CI monitoring available,
//! with both legacy policies preserved behind the kill switch.

use super::{
    ExecutionPromptParams, chore_with_pr, compose_prompt_with_rules, revision_execution,
    revision_task_with_created_via, sample_ci_attempt, sample_conflict_attempt,
};
use crate::driver::checkleft_preamble_sentence_for_options;
use crate::turn_end_wording::restore_in_turn_polling;
use crate::work::{CiRemediation, WorkItem};

const PR: &str = "https://github.com/org/repo/pull/77";

/// Check the final policy render, including fragments inherited from rules.
fn assert_native_wait(label: &str, prompt: &str) {
    let options = crate::driver::LaunchOptions::default();
    let rendered = crate::turn_end_wording::apply(prompt, &options);
    for phrase in [
        "when you are next prompted",
        "When you are next prompted",
        "then end your turn",
        "end your turn again",
        "end your turn,",
        "Never keep a turn open",
        "Do not watch CI inside your turn",
        "behind `propose wait`",
        "keep polling a still-running command",
    ] {
        assert!(!rendered.contains(phrase), "{label}: {phrase}: {rendered}");
    }
    assert!(rendered.contains("native"), "{label}: {rendered}");
    assert!(rendered.contains("real exit"), "{label}: {rendered}");
    assert!(rendered.contains("does not"), "{label}: {rendered}");
    if rendered.contains("--watch") {
        assert!(rendered.contains("such as `gh pr checks"), "{label}: {rendered}");
    }
    // Both legacy flag settings are restorable, but neither overrides native guidance.
    let old = crate::driver::LaunchOptions::builder()
        .disable_native_command_waiting(true)
        .build();
    assert_eq!(crate::turn_end_wording::apply(prompt, &old), prompt);
    let native = crate::driver::LaunchOptions::builder()
        .restore_in_turn_polling(true)
        .build();
    assert_eq!(crate::turn_end_wording::apply(prompt, &native), rendered);
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(dir.path().join(".buildkite")).unwrap();
    std::fs::write(dir.path().join("CHECKS.yaml"), "checks: []\n").unwrap();
    dir
}

fn ci_fix_prompt(attempt: &CiRemediation) -> String {
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    compose_prompt_with_rules(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution(PR))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .ci_attempt(attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    )
}

fn revision_prompt(work_item: &WorkItem, ci_as_checkleft: bool, buildkite: bool) -> String {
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
    compose_prompt_with_rules(if is_conflict {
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
    assert_native_wait("queue CI fix", &prompt);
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
    assert_native_wait("CI fix rebase route", &prompt);
    assert!(prompt.contains("propose wait --reason \"CI re-run\""), "{prompt}");

    let restored = restore_in_turn_polling(&prompt);
    assert!(restored.contains("(`gh pr checks --watch`)"), "{restored}");
    assert!(
        restored.contains("so actually wait for `--watch` to finish."),
        "{restored}"
    );
}

#[test]
fn conflict_and_review_revisions_allow_native_waiting() {
    let conflict = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    let review = chore_with_pr(PR);
    for (label, work_item) in [("conflict", &conflict), ("review", &review)] {
        // CI as build and checkleft gate, CI as build gate only, and CI as
        // checkleft gate only.
        for (ci_as_checkleft, buildkite) in [(true, true), (false, true), (true, false)] {
            let label = format!("{label} revision (checkleft={ci_as_checkleft}, buildkite={buildkite})");
            let prompt = revision_prompt(work_item, ci_as_checkleft, buildkite);
            assert_native_wait(&label, &prompt);
            if buildkite {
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
        assert_native_wait(
            "checkleft preamble",
            &format!(
                "{sentence} {}",
                crate::prompt_fragments::background_wait_declaration("\"$BOSS_BIN\"")
            ),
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
fn generated_rules_allow_native_sessions_and_preserve_first_stop_runs() {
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
            assert_native_wait("generated Codex rules", &rules);
            let rules = crate::turn_end_wording::apply(&rules, &options);
            assert!(rules.contains("normal tool polling and blocking waits"), "{rules}");
            assert!(
                rules.contains("Empty `write_stdin(session_id, chars: \"\")`"),
                "{rules}"
            );
            assert!(rules.contains("must observe its commands before that stop"), "{rules}");
            assert!(!rules.contains("while (!(\"exit_code\" in r))"), "{rules}");
        }
    }
}

#[test]
fn native_policy_preserves_claudes_background_completion_mechanism() {
    let prompt = super::super::tool_use::long_command_directive();
    let native = crate::turn_end_wording::apply(&prompt, &crate::driver::LaunchOptions::default());
    assert!(native.contains("Bash tool's `run_in_background` option"), "{native}");
    assert!(native.contains("propose wait"), "{native}");
    assert!(native.contains("liveness protection"), "{native}");
    assert!(
        native.contains("You are resumed when the background command exits"),
        "{native}"
    );
    assert!(native.contains("read its exit code and log"), "{native}");
    assert!(!native.contains("Do not end a turn"), "{native}");
    assert!(!native.contains("normal tool polling"), "{native}");
}

#[test]
fn bazel_prepush_gate_does_not_duplicate_native_observe_block() {
    let prompt = super::super::bazel_prepush_gate_text(true);
    let rendered = crate::turn_end_wording::apply(&prompt, &crate::driver::LaunchOptions::default());
    let observe_lead = "Use the installed runtime's native long-running command mechanism.";
    assert_eq!(
        rendered.matches(observe_lead).count(),
        1,
        "OBSERVE block should appear once in rendered Bazel pre-push gate:\n{rendered}",
    );
    assert!(
        rendered.contains("Run short commands in the FOREGROUND and read each exit code directly."),
        "{rendered}",
    );
    assert!(rendered.contains("propose wait"), "{rendered}");
}
