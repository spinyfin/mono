//! The conflict-resolution stop conditions: porting is normal conflict work and
//! `architectural_mismatch` is a high bar that closes once the repo owner has
//! decided.

use super::compose_prompt_tests::{revision_execution, revision_task_with_created_via, sample_conflict_attempt};
use super::*;

fn conflict_prompt(attempt: &crate::work::ConflictResolution) -> String {
    let work_item = revision_task_with_created_via(None, "merge-conflict:crz_frag_01");
    compose_execution_prompt(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&revision_execution("https://github.com/org/repo/pull/77"))
            .work_item(&work_item)
            .workspace_path(std::path::Path::new("/tmp/workspace"))
            .conflict_attempt(attempt)
            .pr_template_set(&crate::pr_template::PrTemplateSet::default())
            .build(),
    )
}

#[test]
fn conflict_prompt_names_refactors_as_normal_work_and_sets_a_high_bar_for_a_mismatch() {
    let prompt = conflict_prompt(&sample_conflict_attempt());
    assert!(
        prompt.contains("### Porting is part of conflict resolution"),
        "{prompt}"
    );
    for normal_work in [
        "files moved or deleted on `main`",
        "modules or crates split or renamed",
        "helpers that became private or moved behind a new crate boundary",
        "migrations that must move to another crate's sequence",
        "every commit of the PR conflicting",
        "never grounds to stop",
        "Effort is not a reason to stop",
        "effort-escalation proposal command",
        "propose effort-escalation",
    ] {
        assert!(prompt.contains(normal_work), "missing `{normal_work}`:\n{prompt}");
    }
    for bar in [
        "adds a feature to a subsystem that `main` deleted completely",
        "never meets this bar",
        "--reason architectural_mismatch",
        "--basis <subsystem_deleted|concept_redesigned|behaviour_contradiction>",
        "--attempted-port",
        "--contradiction",
        "--recommendation",
    ] {
        assert!(prompt.contains(bar), "missing `{bar}`:\n{prompt}");
    }
    // A removed abstraction alone is not offered as grounds to stop.
    assert!(
        !prompt.contains("the upstream removed an abstraction this PR"),
        "{prompt}"
    );
}

#[test]
fn conflict_prompt_does_not_offer_a_mismatch_exit_once_the_repo_owner_has_decided() {
    let mut attempt = sample_conflict_attempt();
    attempt.mismatch_exit_barred = true;
    let prompt = conflict_prompt(&attempt);
    assert!(
        prompt.contains("`architectural_mismatch` is **not** an allowed exit for this attempt"),
        "{prompt}",
    );
    assert!(!prompt.contains("--basis <subsystem_deleted"), "{prompt}");
    // The other stop conditions and the porting guidance remain.
    assert!(prompt.contains("`product_decision_required`"));
    assert!(prompt.contains("### Porting is part of conflict resolution"));
}

#[test]
fn a_conflict_the_merge_queue_reported_is_not_settled_by_github_calling_the_pr_mergeable() {
    // brianduff/flunge#2082: the queue evicted the PR for a conflict while
    // GitHub reported it MERGEABLE. A worker told that GitHub is the only
    // authority would read that answer and stop without rebasing.
    let mut attempt = sample_conflict_attempt();
    attempt.event_source = crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION.to_owned();
    let prompt = conflict_prompt(&attempt);

    assert!(prompt.contains("The merge queue evicted this PR"), "{prompt}");
    assert!(
        prompt.contains("`mergeable: MERGEABLE` is therefore NOT evidence"),
        "{prompt}"
    );
    for github_is_the_authority in [
        "it is the only authority on whether this PR conflicts",
        "Only `mergeable: MERGEABLE` supports a claim",
        "This PR was in code review when `main` moved under it",
    ] {
        assert!(
            !prompt.contains(github_is_the_authority),
            "`{github_is_the_authority}` must not be said of a queue conflict:\n{prompt}"
        );
    }

    let ground_truth = prompt.split("### Ground truth:").nth(1).unwrap();
    let rebase = ground_truth
        .find("workspace local-rebase --pr")
        .unwrap_or_else(|| panic!("the rebase must be mandated:\n{prompt}"));
    let mergeable_query = ground_truth
        .find("--json mergeable,mergeStateStatus")
        .unwrap_or_else(|| panic!("the post-push mergeable query must remain:\n{prompt}"));
    assert!(rebase < mergeable_query, "the rebase comes first:\n{prompt}");
    assert!(
        prompt.contains("the engine resubmits it to the merge queue when this revision lands"),
        "{prompt}"
    );
    // The local-state hazards apply whoever reported the conflict.
    assert!(
        prompt.contains("Divergent change ids make local revsets lie"),
        "{prompt}"
    );
    assert!(
        prompt.contains("A non-zero exit from any `jj` or `gh` command"),
        "{prompt}"
    );
}

#[test]
fn a_queue_conflict_with_nothing_to_push_is_finished_with_no_changes_needed() {
    let mut attempt = sample_conflict_attempt();
    attempt.event_source = crate::work::CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION.to_owned();
    let prompt = conflict_prompt(&attempt);
    let step_three = prompt
        .split("**3. If the rebase leaves the branch exactly where it was**")
        .nth(1)
        .unwrap_or_else(|| panic!("step 3 must remain:\n{prompt}"));
    assert!(step_three.contains("--outcome no-changes-needed"), "{prompt}");
}

#[test]
fn a_conflict_github_reported_keeps_github_as_the_authority() {
    let prompt = conflict_prompt(&sample_conflict_attempt());
    assert!(
        prompt.contains("This PR was in code review when `main` moved under it"),
        "{prompt}"
    );
    assert!(
        prompt.contains("it is the only authority on whether this PR conflicts"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Divergent change ids make local revsets lie"),
        "{prompt}"
    );
    assert!(!prompt.contains("The merge queue evicted this PR"), "{prompt}");
}
