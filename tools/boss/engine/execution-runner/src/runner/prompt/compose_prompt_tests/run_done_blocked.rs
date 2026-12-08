//! When `run_done_proposals_seam` is on, revision prompts must end a
//! run-ending block through `propose done --outcome blocked` rather than
//! teaching `propose blocked` then stop.

use super::{
    ExecutionPromptParams, base_execution, bazel_workspace, chore_without_pr, compose_execution_prompt,
    revision_execution, revision_task_with_created_via, sample_ci_attempt, sample_conflict_attempt,
};

fn blocked_section(prompt: &str) -> &str {
    const HEADING: &str = "## If you are blocked or the work is bigger than estimated";
    let start = prompt
        .find(HEADING)
        .unwrap_or_else(|| panic!("prompt must include the blocked section:\n{prompt}"));
    let rest = &prompt[start..];
    let end = rest[HEADING.len()..]
        .find("\n## ")
        .map(|i| i + HEADING.len())
        .unwrap_or(rest.len());
    &rest[..end]
}

fn assert_run_done_blocked_section(prompt: &str, worker_signal_seam_on: bool) {
    let section = blocked_section(prompt);
    assert!(
        section.contains("propose done --outcome blocked")
            && section.contains("question or prerequisite flags")
            && section.contains("--blocked-command-evidence-file"),
        "run_done seam on: blocked section must teach propose done as the run-ending channel:\n{section}",
    );
    assert!(
        section.contains("only flags a concern while continuing"),
        "run_done seam on: blocked section must keep the live signal as a while-continuing flag:\n{section}",
    );
    assert!(
        section.contains("**Bootstrap fallback only:**") && section.contains("[blocked] reason=\"<why>\""),
        "run_done seam on: blocked section must keep the unreachable-CLI bootstrap fallback:\n{section}",
    );
    assert!(
        !section.contains("propose blocked --reason \"<why>\"`** — you cannot proceed without a human decision")
            && !section.contains("**`[blocked] reason=\"<why>\"`** — you cannot proceed without a human decision"),
        "run_done seam on: blocked section must not teach the live signal as the run-ending channel:\n{section}",
    );
    if worker_signal_seam_on {
        assert!(
            section.contains("propose blocked --reason \"<why>\"` only flags a concern while continuing"),
            "run_done + worker_signal on: propose blocked is the live-run flag:\n{section}",
        );
    } else {
        assert!(
            section.contains("[blocked] reason=\"<why>\"` marker only flags a concern while continuing"),
            "run_done on, worker_signal off: the marker is the live-run flag:\n{section}",
        );
    }
}

#[test]
fn queue_ci_revision_prompt_does_not_teach_live_signal_then_stop_when_run_done_seam_is_on() {
    let ws = bazel_workspace();
    let work_item = revision_task_with_created_via(None, "ci-fix:crm_frag_01");
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some("merge_queue_rebounce".into());
    attempt.before_commit_sha = Some("queue-commit".into());
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(ws.path())
            .ci_attempt(&attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("## Merge-queue CI verification"),
        "queue-CI revision must carry the merge-queue fragment:\n{prompt}",
    );
    assert!(
        prompt.contains("propose done --outcome blocked") && prompt.contains("--blocked-command-evidence-file"),
        "queue-CI revision, run_done seam on: unresolvable failures must end via propose done:\n{prompt}",
    );
    assert!(
        !prompt.contains(
            "propose blocked --reason \"...\"` naming the failing/timed-out command and its output, and stop"
        ),
        "queue-CI revision must not teach propose blocked then stop next to the terminal path:\n{prompt}",
    );
    assert!(
        !prompt.contains("propose blocked --reason \"...\"` naming the failure and stop"),
        "queue-CI revision must not teach the conflict-gate live-signal-then-stop sentence:\n{prompt}",
    );
    assert_run_done_blocked_section(&prompt, true);
}

#[test]
fn conflict_revision_gate_points_at_propose_done_when_run_done_seam_is_on() {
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
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("propose done --outcome blocked --summary \"<blocker>\"")
            && prompt.contains("--blocked-command-evidence-file"),
        "run_done seam on: conflict-resolution gate must end a failed build via propose done:\n{prompt}",
    );
    assert!(
        !prompt.contains(
            "Do NOT idle waiting on a wedged build; call `\"$BOSS_BIN\" propose blocked --reason \"...\"` naming the failure and stop."
        ),
        "run_done seam on: conflict-resolution gate must not teach live-signal-then-stop:\n{prompt}",
    );
    assert_run_done_blocked_section(&prompt, true);
}

#[test]
fn revision_directive_steers_blocked_progress_to_propose_done_when_run_done_seam_is_on() {
    let work_item = revision_task_with_created_via(None, "operator");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert!(
        prompt.contains("\"$BOSS_BIN\" propose done --outcome blocked --summary \"<blocker>\"")
            && prompt.contains("--blocked-command-evidence-file"),
        "revision prompt, both seams on: must steer a run-ending block to propose done:\n{prompt}",
    );
    assert!(
        prompt.contains("propose blocked") && prompt.contains("only flags a concern while continuing"),
        "revision prompt, both seams on: propose blocked remains the live-run flag:\n{prompt}",
    );
    assert!(
        !prompt.contains(
            "propose blocked --reason \"...\"` naming the failing/timed-out command and its output, and stop"
        ) && !prompt.contains("propose blocked --reason \"...\"` naming the failure and stop"),
        "revision prompt, both seams on: must not teach live-signal-then-stop:\n{prompt}",
    );
    assert_run_done_blocked_section(&prompt, true);
}

#[test]
fn chore_prompt_blocked_section_routes_run_ending_blocks_to_propose_done_when_run_done_seam_is_on() {
    let execution = base_execution();
    let work_item = chore_without_pr();
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&execution)
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .worker_signal_proposals_seam_enabled(true)
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert_run_done_blocked_section(&prompt, true);
}

#[test]
fn revision_prompt_blocked_section_uses_marker_as_live_flag_when_worker_signal_seam_is_off() {
    let work_item = revision_task_with_created_via(None, "operator");
    let prompt = compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .run_done_proposals_seam_enabled(true)
            .build(),
    );
    assert_run_done_blocked_section(&prompt, false);
}
