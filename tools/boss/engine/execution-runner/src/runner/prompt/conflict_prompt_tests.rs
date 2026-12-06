//! The conflict-resolution stop conditions: porting is normal conflict work and
//! `architectural_mismatch` is a high bar that closes once the repo owner has
//! decided.

use super::compose_prompt_tests::{
    base_execution, bazel_workspace, chore_with_pr, chore_without_pr, revision_execution,
    revision_task_with_created_via, sample_ci_attempt, sample_conflict_attempt,
};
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
        "\"$BOSS_BIN\" propose effort-escalation",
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

#[test]
fn every_worker_kind_and_driver_teaches_effort_proposals_without_retired_markers() {
    let ws = bazel_workspace();
    let conflict = sample_conflict_attempt();
    let ci = sample_ci_attempt();
    let registry = crate::driver::DriverRegistry::default();
    let all_kinds = [
        ExecutionKind::TaskImplementation,
        ExecutionKind::ChoreImplementation,
        ExecutionKind::ProjectDesign,
        ExecutionKind::ProductDesign,
        ExecutionKind::InvestigationImplementation,
        ExecutionKind::RevisionImplementation,
        ExecutionKind::ConflictResolution,
        ExecutionKind::CiRemediation,
        ExecutionKind::PrReview,
        ExecutionKind::PrReviewGuide,
        ExecutionKind::AutomationTriage,
        ExecutionKind::AnswerAgent,
        ExecutionKind::Progression,
    ];
    for kind in all_kinds {
        let mut execution = base_execution();
        execution.kind = kind.clone();
        let work_item = if kind == ExecutionKind::RevisionImplementation {
            chore_with_pr("https://github.com/org/repo/pull/42")
        } else {
            chore_without_pr()
        };
        for seam in [false, true] {
            for slim in [false, true] {
                let prompt = compose_execution_prompt(
                    ExecutionPromptParams::builder()
                        .review_signal_checks(|_| &[])
                        .execution(&execution)
                        .work_item(&work_item)
                        .workspace_path(ws.path())
                        .maybe_conflict_attempt((kind == ExecutionKind::RevisionImplementation).then_some(&conflict))
                        .maybe_ci_attempt((kind == ExecutionKind::CiRemediation).then_some(&ci))
                        .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                        .run_done_proposals_seam_enabled(seam)
                        .slim_worker_brief(slim)
                        .build(),
                );
                assert_eq!(
                    prompt.matches("## If the work is bigger than estimated").count(),
                    1,
                    "prompt for {kind:?} (seam={seam}, slim={slim}) must teach effort proposals exactly once:\n{prompt}",
                );
                assert!(
                    !prompt.contains("[effort-escalation]"),
                    "prompt for {kind:?} (seam={seam}, slim={slim}) must not contain retired [effort-escalation] marker:\n{prompt}",
                );
                assert!(
                    !prompt.contains("effort-escalation marker"),
                    "prompt for {kind:?} (seam={seam}, slim={slim}) must not reference retired effort-escalation marker:\n{prompt}",
                );
                assert!(
                    prompt.contains(
                        "\"$BOSS_BIN\" propose effort-escalation --level <trivial|small|medium|large|max> --reason"
                    ),
                    "prompt for {kind:?} (seam={seam}, slim={slim}) must teach `$BOSS_BIN propose effort-escalation --level … --reason`:\n{prompt}",
                );
            }
            for slug in registry.slugs() {
                let driver = registry.require(slug).unwrap();
                let setup = crate::worker_setup::WorkerSetupInput::builder()
                    .run_id(execution.id.clone())
                    .lease_id("lease-1")
                    .workspace_path(ws.path().to_path_buf())
                    .events_socket_path(std::path::PathBuf::from("/tmp/events.sock"))
                    .boss_event_path(std::path::PathBuf::from("/tmp/boss-event"))
                    .execution_kind(kind.as_str())
                    .worker_kind(crate::worker_setup::worker_kind_for_execution(&kind))
                    .run_done_proposals_seam_enabled(seam)
                    .build();
                let boss = crate::worker_setup::worker_boss_invocation(slug, &setup.worker_kind);
                let rules = crate::worker_setup::render_claude_md_with_invocation(
                    &setup,
                    &driver.agent_rules_preamble(true),
                    driver.descriptor().config_dir,
                    boss,
                );
                assert!(
                    rules.contains(&format!(
                        "{boss} propose effort-escalation --level <trivial|small|medium|large|max> --reason"
                    )),
                    "worker rules for {kind:?} on driver {slug} (seam={seam}) must teach effort proposals:\n{rules}",
                );
                assert!(
                    rules.contains("the response states whether effort was applied or attention was filed")
                        && rules
                            .contains("Attention-only outcome: Submission does not change effort or release the run")
                        && rules.contains("Unless the response explicitly says effort was changed, treat the submission as attention-only and continue the work")
                        && rules.contains("Follow that response for what to do next"),
                    "worker rules must defer to the submission outcome:\n{rules}",
                );
                assert!(
                    !rules.contains("[effort-escalation]"),
                    "worker rules for {kind:?} on driver {slug} (seam={seam}) must not contain retired [effort-escalation] marker:\n{rules}",
                );
            }
        }
    }
}
