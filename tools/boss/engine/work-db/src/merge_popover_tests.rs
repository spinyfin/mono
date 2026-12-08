use super::*;
use boss_protocol::{MergeBlockingState, TaskKind, TaskStatus};

fn card() -> Task {
    Task::builder()
        .id("card")
        .product_id("product")
        .name("Change")
        .description("")
        .created_at("")
        .updated_at("")
        .kind(TaskKind::Chore)
        .status(TaskStatus::InReview)
        .pr_url("https://github.com/example/repo/pull/42")
        .build()
}

#[test]
fn repaired_queue_conflict_shows_current_review_wait_instead_of_manual_resolution() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.blocked_reason = Some("merge_conflict".into());
    task.ai_review_state = Some("stale".into());
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url("https://github.com/example/repo/pull/42")
            .status("active")
            .approved_head_sha("0610e17")
            .requested_at("1")
            .build(),
    );
    task.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: "queue_rejected_conflict".into(),
        badge_label: "Conflict".into(),
        status_line: "Rejected".into(),
        tooltip: "The merge queue found a conflict".into(),
        next_actor: Some("human".into()),
        next_step: Some("Your action: resolve the merge conflict, then merge again.".into()),
        popover_title: None,
    }));
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: waiting for AI review");
    assert!(result.detail.contains("do not need to request the merge again"));
    assert!(!result.detail.contains("resolve"));
    assert!(!result.detail.contains("0610e17"));
}

#[test]
fn failed_review_does_not_claim_that_boss_is_still_working() {
    let mut task = card();
    task.merge_queue_state = Some("auto_merge_enabled".into());
    task.review_blocked_category = Some("review_gave_up".into());
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: AI review needs attention");
    assert_eq!(result.tone, "attention");
    assert!(result.detail.contains("Open the pull request"));
}

#[test]
fn failed_pause_is_actionable_without_exposing_raw_error_details() {
    let mut task = card();
    task.merge_queue_detail = Some(r#"{"disarm_error":"failed for 0610e17"}"#.into());
    let status = resolve(&task, None);
    assert_eq!(status.summary, "Merge: could not pause merging");
    assert!(status.detail.contains("Open the pull request"));
    assert!(!status.detail.contains("0610e17"));
}

#[test]
fn current_conflict_wins_over_historical_resolution_and_review() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.ai_review_state = Some("stale".into());
    task.merge_queue_detail = Some(r#"{"state":"dequeued","head_sha":"0610e17"}"#.into());
    task.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: "queue_rejected_conflict".into(),
        badge_label: "Conflict".into(),
        status_line: "Rejected".into(),
        tooltip: "Historical diagnostics 0610e17".into(),
        next_actor: Some("human".into()),
        next_step: None,
        popover_title: None,
    }));
    let actual = resolve(&task, None);
    assert_eq!(actual.summary, "Merge: conflict needs attention");
    assert_eq!(
        actual.detail,
        "The pull request could not merge because of a conflict. Resolve the conflict, then request the merge again."
    );
    assert!(!actual.detail.contains("0610e17"));
    assert!(!actual.detail.contains("cleared"));
    task.merge_queue_state = Some("resolving_conflicts".into());
    let resolving = resolve(&task, None);
    assert_eq!(resolving.summary, "Merge: resolving conflicts");
    assert!(!resolving.detail.contains("Resolve the conflict"));
}

#[test]
fn missing_pr_and_completed_merge_win_over_stale_signals() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.merge_queue_state = Some("merged".into());
    assert_eq!(resolve(&task, None).tone, "good");
    task.pr_url = None;
    assert_eq!(resolve(&task, None).summary, "Merge: no pull request");
}

#[test]
fn revision_and_review_states_explain_who_acts_next() {
    let mut task = card();
    task.has_in_progress_revision = true;
    task.ai_review_state = Some("reviewed_with_findings".into());
    assert_eq!(resolve(&task, None).summary, "Merge: updating the pull request");
    task.in_revision_blocked_only = true;
    assert_eq!(resolve(&task, None).summary, "Merge: changes need attention");
    task.has_in_progress_revision = false;
    assert_eq!(resolve(&task, None).summary, "Merge: review findings need attention");
    task.ai_review_state = None;
    task.review_required_state = Some("changes_requested".into());
    assert_eq!(resolve(&task, None).summary, "Merge: changes requested");
}

#[test]
fn failed_checks_take_precedence_over_queue_waiting() {
    let mut task = card();
    task.merge_queue_state = Some("queued".into());
    task.ci_required_state = Some("fail".into());
    assert_eq!(resolve(&task, None).summary, "Merge: checks failed");
    task.ci_required_state = Some("success".into());
    assert_eq!(resolve(&task, None).summary, "Merge: in queue");
}

#[test]
fn pending_review_uses_plain_language_without_exposing_commit_ids() {
    let mut task = card();
    task.merge_queue_state = Some("auto_merge_enabled".into());
    for state in ["reviewing", "review_queued", "stale", "not_reviewed"] {
        task.ai_review_state = Some(state.into());
        let result = resolve(&task, None);
        assert_eq!(result.summary, "Merge: waiting for AI review");
        assert!(!result.detail.contains("head"));
        assert!(!result.detail.contains("scheduled"));
    }
}

fn intent(task: &mut Task, state: &str, detail: Option<&str>) {
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .status(state)
            .approved_head_sha("0610e17")
            .requested_at("1")
            .maybe_detail(detail)
            .build(),
    );
}

fn block(task: &mut Task, kind: &str, actor: &str, cause: &str, action: &str) {
    task.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: kind.into(),
        badge_label: "Blocked".into(),
        status_line: cause.into(),
        tooltip: cause.into(),
        next_actor: Some(actor.into()),
        next_step: Some(action.into()),
        popover_title: None,
    }));
}

#[test]
fn revision_with_parent_pr_receives_engine_status() {
    let mut task = card();
    task.revision_parent_pr_url = task.pr_url.take();
    let mut tasks = vec![task];
    attach(&mut tasks, &mut [], &HashMap::new());
    let result = tasks[0].merge_popover_status.as_ref().unwrap();
    assert_eq!(result.summary, "Merge: see parent card");
    assert!(result.detail.contains("Open the parent card"));
}

#[test]
fn stopped_requests_explain_the_outcome_without_raw_errors() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    for (detail, summary, cause) in [
        (
            r#"{"source":"conflict_resolution","paused_label":"Merge paused: conflict resolution was stopped manually"}"#,
            "Merge: paused",
            "stopped manually",
        ),
        (
            r#"{"source":"ci_merge_rebase","paused_label":"Merge paused: rebased onto main; CI still failing"}"#,
            "Merge: paused",
            "checks still failed",
        ),
        (
            r#"{"source":"conflict_resolution","rearm_error":"internal error 0610e17"}"#,
            "Merge: could not resume merging",
            "could not turn automatic merging back on",
        ),
        (
            r#"{"source":"conflict_resolution","status_label":"Merged on GitHub before auto-merge could be turned off"}"#,
            "Merge: merged before pause",
            "merged before",
        ),
    ] {
        task.merge_queue_detail = Some(detail.into());
        let result = resolve(&task, None);
        assert_eq!(result.summary, summary);
        assert!(result.detail.contains(cause), "{}", result.detail);
        assert!(!result.detail.contains("0610e17"));
        assert!(!result.detail.contains("internal error"));
    }
    intent(&mut task, "disarm_pending", None);
    task.merge_queue_detail =
        Some(r#"{"source":"ci_repair","paused_label":"Merge requested: waiting for automatic CI repair"}"#.into());
    assert_eq!(resolve(&task, None).summary, "Merge: repairing checks");
}

#[test]
fn recovered_queue_eviction_continues_the_active_request() {
    let mut task = card();
    intent(&mut task, "active", None);
    block(
        &mut task,
        "queue_rejected_ci",
        "human",
        "Checks failed",
        "Your action: request again.",
    );
    task.ci_required_state = Some("success".into());
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: requested");
    assert!(result.detail.contains("do not need to request"));
    task.ci_required_state = Some("in_progress".into());
    assert_eq!(resolve(&task, None).summary, "Merge: waiting for checks");
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("stale".into());
    assert_eq!(resolve(&task, None).summary, "Merge: waiting for AI review");
}

#[test]
fn current_head_automatic_retry_does_not_require_a_revision_or_manual_request() {
    let mut task = card();
    intent(&mut task, "active", None);
    task.ci_required_state = Some("fail".into());
    task.ci_failure_classifications.push(
        boss_protocol::CiFailureClassification::builder()
            .id("retry")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .head_sha("0610e17")
            .check_name("Rust")
            .job_id("job")
            .verdict("infra")
            .decision("retried")
            .created_at("1")
            .build(),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: retrying checks");
    assert!(!result.detail.contains("request the merge again"));
    let mut exhausted = task.ci_failure_classifications[0].clone();
    exhausted.decision = "fallback_retry_failed".into();
    task.ci_failure_classifications.insert(0, exhausted);
    assert_eq!(resolve(&task, None).summary, "Merge: checks failed");
}

#[test]
fn merge_review_preserves_full_finding_and_removes_presentation_prefixes() {
    let mut task = card();
    let finding = "Automatic repair changed how pending requests resume. ".repeat(40);
    intent(
        &mut task,
        "needs_review",
        Some(&format!("Review before merging: {finding}")),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: review needed");
    assert_eq!(
        result.detail,
        format!(
            "{}\nReview these changes, then request the merge again.",
            finding.trim()
        )
    );
    assert!(!result.detail.contains("Review before merging"));
    block(
        &mut task,
        "merge_blocked",
        "human",
        "For older head 0610e17 (current head 72498e1): Removed from the merge queue.",
        "Your action: check why it was removed, then merge again.",
    );
    intent(&mut task, "ended", None);
    let result = resolve(&task, None);
    assert_eq!(
        result.detail,
        "Removed from the merge queue.\ncheck why it was removed, then merge again."
    );
    task.merge_blocking_state = None;
    intent(
        &mut task,
        "ended",
        Some("The request ended because this item was parked."),
    );
    assert!(resolve(&task, None).detail.contains("item was parked"));
}

#[test]
fn deferred_conflicts_and_boss_work_explain_the_next_actor() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.conflict_resolution_deferred = true;
    assert_eq!(resolve(&task, None).summary, "Merge: waiting to resolve conflicts");
    task.pr_mergeable_state = Some("mergeable".into());
    block(&mut task, "merge_paused", "boss", "Waiting for repair", "Wait.");
    assert_eq!(resolve(&task, None).summary, "Merge: waiting for Boss");
}

#[test]
fn runtime_dispatch_hold_is_rendered_in_the_engine_status() {
    let mut task = card();
    intent(&mut task, "active", None);
    task.ai_review_state = Some("review_queued".into());
    let runtime = TaskRuntime::builder()
        .work_item_id("card")
        .dispatch_wait_reason("dispatch_paused")
        .dispatch_wait_label("Dispatch is paused")
        .build();
    let runtimes = HashMap::from([("card", &runtime)]);
    let mut tasks = vec![task];
    attach(&mut tasks, &mut [], &runtimes);
    let result = tasks[0].merge_popover_status.as_ref().unwrap();
    assert_eq!(result.summary, "Merge: AI review has not started");
    assert!(result.detail.contains("Dispatch is paused"));
    assert!(result.detail.contains("Resume dispatch"));
    let mut quota_runtime = runtime.clone();
    quota_runtime.dispatch_wait_reason = Some("driver_quota".into());
    quota_runtime.dispatch_wait_label = Some("Provider quota exhausted".into());
    let quota = resolve(&tasks[0], Some(&quota_runtime));
    assert!(quota.detail.contains("Wait for provider quota"));
}

#[test]
fn ordinary_review_wait_is_not_reported_as_a_dispatch_hold() {
    let mut task = card();
    intent(&mut task, "active", None);
    task.ai_review_state = Some("stale".into());
    let runtime = TaskRuntime::builder()
        .work_item_id("card")
        .dispatch_wait_reason("review_batch")
        .dispatch_wait_label("Awaiting review batch")
        .build();
    assert_eq!(resolve(&task, Some(&runtime)).summary, "Merge: waiting for AI review");
}
