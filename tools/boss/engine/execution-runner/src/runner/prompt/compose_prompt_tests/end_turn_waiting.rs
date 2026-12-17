//! No composed prompt keeps a worker in its turn to wait for CI, and the
//! `end_turn_while_waiting` kill switch puts the in-session waiting back.

use super::{
    ExecutionPromptParams, chore_with_pr, compose_prompt_with_rules, revision_execution,
    revision_task_with_created_via, sample_ci_attempt, sample_conflict_attempt,
};
use crate::driver::checkleft_preamble_sentence_for_options;
use crate::turn_end_wording::restore_in_turn_polling;
use crate::work::{CiRemediation, WorkItem};

const PR: &str = "https://github.com/org/repo/pull/77";

/// Wording that tells a worker to sit in its turn until CI reports.
const IN_SESSION_WAITS: &[&str] = &[
    "--watch",
    "do not end your turn",
    "wait again",
    "wait on CI",
    "waiting on CI",
    "wait on the PR's CI",
    "wait for every",
    "Wait for CI",
    "CI-wait",
    "to settle",
];

fn assert_no_in_session_wait(label: &str, prompt: &str) {
    for phrase in IN_SESSION_WAITS {
        assert!(!prompt.contains(phrase), "{label}: still says {phrase:?}:\n{prompt}");
    }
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
    assert_no_in_session_wait("queue CI fix", &prompt);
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
    assert_no_in_session_wait("CI fix rebase route", &prompt);
    assert!(prompt.contains("propose wait --reason \"CI re-run\""), "{prompt}");

    let restored = restore_in_turn_polling(&prompt);
    assert!(restored.contains("(`gh pr checks --watch`)"), "{restored}");
    assert!(
        restored.contains("so actually wait for `--watch` to finish."),
        "{restored}"
    );
}

#[test]
fn conflict_and_review_revisions_never_wait_for_ci_inside_the_turn() {
    let conflict = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    let review = chore_with_pr(PR);
    for (label, work_item) in [("conflict", &conflict), ("review", &review)] {
        // CI as build and checkleft gate, CI as build gate only, and CI as
        // checkleft gate only.
        for (ci_as_checkleft, buildkite) in [(true, true), (false, true), (true, false)] {
            let label = format!("{label} revision (checkleft={ci_as_checkleft}, buildkite={buildkite})");
            let prompt = revision_prompt(work_item, ci_as_checkleft, buildkite);
            assert_no_in_session_wait(&label, &prompt);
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
        assert_no_in_session_wait("checkleft preamble", sentence);
        assert!(sentence.contains("behind `propose wait`"), "{sentence}");
        let restored = restore_in_turn_polling(sentence);
        assert!(
            restored.contains("Wait for CI after pushing and fix any checkleft"),
            "{restored}"
        );
    }
}
