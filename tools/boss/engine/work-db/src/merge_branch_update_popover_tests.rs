use super::*;

fn card(reason: &str) -> Task {
    let mut task = Task::builder()
        .id("branch-update")
        .product_id("fixture")
        .name("Update before merging")
        .description("")
        .created_at("")
        .updated_at("")
        .kind(boss_protocol::TaskKind::Chore)
        .status(TaskStatus::InReview)
        .pr_url("https://github.com/example/repo/pull/42")
        .pr_mergeable_state("mergeable")
        .ci_required_state("success")
        .ai_review_state("reviewed_all_clear")
        .build();
    task.merge_intent = Some(
        MergeIntent::builder()
            .id("request")
            .work_item_id(&task.id)
            .pr_url(task.pr_url.as_ref().unwrap())
            .status("active")
            .approved_head_sha("updated")
            .requested_at("1")
            .reason(reason)
            .detail("Updating branch with main. GitHub requires the pull request to be up to date before merging.")
            .build(),
    );
    task
}

fn fixtures() -> Vec<Task> {
    let mut needs_update = card("waiting_for_branch_update");
    needs_update.merge_intent.as_mut().unwrap().detail =
        Some("The approved branch needs an update from its base before merging.".into());
    let updating = card("updating_branch");
    let mut waiting = card("branch_update_ci");
    waiting.ci_required_state = Some("in_progress".into());
    let ready = card("branch_update_ci");
    let mut stopped = card("branch_update_stopped");
    let intent = stopped.merge_intent.as_mut().unwrap();
    intent.status = MERGE_INTENT_NEEDS_REVIEW.into();
    intent.detail = Some("The pull request is still behind its base branch. Automatic updates stopped at the limit of one attempt per head and three updates per merge request. Check the branch and request the merge again when ready.".into());
    let mut disabled = stopped.clone();
    disabled.merge_intent.as_mut().unwrap().detail = Some("This pull request needs an update from its base branch. Automatic branch updates are disabled. Update the branch, then request the merge again.".into());
    let mut failed = stopped.clone();
    failed.merge_intent.as_mut().unwrap().detail = Some(
        "GitHub could not confirm the branch update. Check the pull request, then request the merge again.".into(),
    );
    vec![needs_update, updating, waiting, ready, stopped, disabled, failed]
}

#[test]
fn branch_update_popover_names_progress_and_next_actor() {
    let items = fixtures();
    let needs_update = resolve(&items[0], None);
    assert_eq!(needs_update.summary, "Merge: branch needs update");
    assert_eq!(needs_update.next_actor.as_deref(), Some("boss"));
    assert!(!needs_update.detail.contains("Boss is checking"));
    let updating = resolve(&items[1], None);
    assert_eq!(updating.summary, "Merge: updating branch");
    assert_eq!(updating.next_actor.as_deref(), Some("boss"));
    let waiting = resolve(&items[2], None);
    assert_eq!(waiting.summary, "Merge: waiting for CI after update");
    assert_eq!(waiting.next_actor.as_deref(), Some("external"));
    assert_eq!(resolve(&items[3], None).summary, "Merge: branch updated");
    for item in &items[4..] {
        let stopped = resolve(item, None);
        assert_eq!(stopped.summary, "Merge: branch update needs attention");
        assert_eq!(stopped.next_actor.as_deref(), Some("human"));
        assert_eq!(stopped.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST));
        assert_eq!(
            stopped.detail,
            item.merge_intent.as_ref().unwrap().detail.as_deref().unwrap()
        );
    }
    assert!(!resolve(&items[3], None).detail.contains("CI passed"));
}

/// Export the real engine projection for the isolated SwiftUI capture harness.
#[test]
fn export_branch_update_popover_capture() {
    let Some(output) = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR") else {
        return;
    };
    let mut items = fixtures();
    for (index, task) in items.iter_mut().enumerate() {
        task.id = format!("branch-update-{index}");
        task.merge_popover_status = Some(resolve(task, None));
    }
    std::fs::write(
        std::path::Path::new(&output).join("branch-update-popovers.json"),
        serde_json::to_vec_pretty(&items).unwrap(),
    )
    .unwrap();
}
