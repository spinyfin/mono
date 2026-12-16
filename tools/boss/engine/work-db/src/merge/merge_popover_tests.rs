fn disclosure_text(status: &boss_protocol::MergePopoverStatus) -> String {
    format!(
        "{}\n{}",
        status.details.join("\n"),
        serde_json::to_string(&status.repair_review).unwrap()
    )
}

use super::*;
use crate::WorkDbTestCreators;
use boss_protocol::{
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_REMERGE_REFUSED,
    MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST, MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS,
    MERGE_POPOVER_ACTION_REQUEST_MERGE, MergeBlockingState, TaskKind, TaskStatus,
};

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
fn queue_conflict_waits_for_durable_reconciliation_before_showing_review_wait() {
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
        next_step: Some("Your action: request merge so Boss can resolve the conflict.".into()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }));
    let result = resolve(&task, None);
    assert_eq!(result.next_actor.as_deref(), Some("human"));
    assert!(
        result.detail.to_lowercase().contains("resolve the conflict"),
        "{}",
        result.detail
    );
    task.merge_blocking_state = None;
    task.blocked_reason = None;
    let result = resolve_with_admission(&task, None, None, true);
    assert_eq!(result.summary, "Merge: waiting for AI review");
    assert!(result.detail.contains("scheduling AI review"));
    assert!(result.detail.contains("Your merge request remains active"));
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
        conflict_fix_failed: false,
        active_revision_id: None,
    }));
    let actual = resolve(&task, None);
    assert_eq!(actual.summary, "Merge: conflict needs attention");
    assert_eq!(
        actual.detail,
        "The pull request conflicts with its base branch.\nRequest merge so Boss can resolve the conflict."
    );
    assert_eq!(actual.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
    assert!(!actual.detail.contains("0610e17"));
    assert!(!actual.detail.contains("cleared"));
    task.merge_queue_state = Some("resolving_conflicts".into());
    let resolving = resolve(&task, None);
    assert_eq!(resolving.summary, "Merge: resolving conflicts");
    assert!(!resolving.detail.contains("Resolve the conflict"));
}

#[test]
fn standing_merge_request_on_a_conflict_is_the_engines_to_resolve() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url("https://github.com/example/repo/pull/42")
            .status("active")
            .requested_at("1")
            .build(),
    );
    let signals = crate::merge_blocking::MergeBlockingSignals::default();
    crate::merge_blocking::project(&mut task, Some(&signals));
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: resolving conflicts");
    assert_eq!(result.next_actor.as_deref(), Some("boss"));
    assert_ne!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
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
    task.merge_revision_work = Some("PR #4361 review: 2 finding(s) is running".into());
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
    for state in ["reviewing", "review_queued"] {
        task.ai_review_state = Some(state.into());
        let result = resolve(&task, None);
        assert_eq!(result.summary, "Merge: waiting for AI review");
        assert!(!result.detail.contains("head"));
        assert!(!result.detail.contains("scheduled"));
    }
    for state in ["stale", "not_reviewed"] {
        task.ai_review_state = Some(state.into());
        let result = resolve(&task, None);
        assert_eq!(result.summary, "Merge: AI review has not started");
        assert_eq!(result.next_actor.as_deref(), Some("human"));
        assert_eq!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_START_REVIEW));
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
        conflict_fix_failed: false,
        active_revision_id: None,
    }));
}

#[test]
fn revision_with_parent_pr_receives_engine_status() {
    let mut task = card();
    task.revision_parent_pr_url = task.pr_url.take();
    let mut tasks = vec![task];
    let db = crate::WorkDb::open_in_memory().unwrap();
    attach(&db.connect().unwrap(), &mut tasks, &mut [], &HashMap::new());
    let result = tasks[0].merge_popover_status.as_ref().unwrap();
    assert_eq!(result.summary, "Merge: parent pull request");
    assert!(result.detail.contains("Open the pull request"));
}

#[test]
fn stopped_requests_explain_the_outcome_without_raw_errors() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    for (detail, summary, cause) in [
        (
            r#"{"source":"conflict_resolution","paused_label":"Merge paused: conflict resolution was stopped manually"}"#,
            "Merge: paused",
            "automatic conflict fix stopped",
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
    assert!(result.detail.contains("Your merge request remains active"));
    task.ci_required_state = Some("in_progress".into());
    assert_eq!(resolve(&task, None).summary, "Merge: waiting for checks");
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("stale".into());
    assert_eq!(
        resolve_with_admission(&task, None, None, true).summary,
        "Merge: waiting for AI review"
    );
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
        format!("{REPAIR_UNCONFIRMED}\nOpen the pull request to inspect the changes, then request the merge again.")
    );
    let review = result.repair_review.as_ref().unwrap();
    assert!(review.items.is_empty());
    assert_eq!(review.primary_concern.as_deref(), Some(finding.trim()));
    assert!(review.detail.is_empty(), "{}", review.detail);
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
        "The pull request is not ready to merge. Open the pull request to inspect its requirements, then request the merge again."
    );
    task.merge_blocking_state = None;
    intent(
        &mut task,
        "ended",
        Some("The request ended because this item was parked."),
    );
    assert!(disclosure_text(&resolve(&task, None)).contains("item was parked"));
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
    let db = crate::WorkDb::open_in_memory().unwrap();
    attach(&db.connect().unwrap(), &mut tasks, &mut [], &runtimes);
    let result = tasks[0].merge_popover_status.as_ref().unwrap();
    assert_eq!(result.summary, "Merge: AI review has not started");
    assert!(result.detail.contains("Dispatch is paused"));
    assert!(result.detail.contains("Resume dispatch"));
    let mut quota_runtime = runtime.clone();
    quota_runtime.dispatch_wait_reason = Some("driver_quota".into());
    quota_runtime.dispatch_wait_label = Some("Provider quota exhausted".into());
    let quota = resolve(&tasks[0], Some(&quota_runtime));
    assert!(
        quota
            .detail
            .contains("The review starts when provider quota is available."),
        "{}",
        quota.detail
    );
    let mut admission_runtime = runtime.clone();
    admission_runtime.dispatch_wait_reason = Some("driver_cli_admission".into());
    admission_runtime.dispatch_wait_label = Some("Waiting for claude CLI admission: sign-in required".into());
    let admission = resolve(&tasks[0], Some(&admission_runtime));
    assert_eq!(admission.summary, "Merge: AI review has not started");
    assert!(admission.detail.contains("sign-in required"), "{}", admission.detail);
    assert!(
        admission
            .detail
            .contains("The review starts once a driver's CLI is admitted."),
        "{}",
        admission.detail
    );
}

#[test]
fn ordinary_review_wait_is_not_reported_as_a_dispatch_hold() {
    let mut task = card();
    intent(&mut task, "active", None);
    task.ai_review_state = Some("review_queued".into());
    let runtime = TaskRuntime::builder()
        .work_item_id("card")
        .dispatch_wait_reason("review_batch")
        .dispatch_wait_label("Awaiting review batch")
        .build();
    assert_eq!(resolve(&task, Some(&runtime)).summary, "Merge: waiting for AI review");
}

fn intent_with(
    task: &mut Task,
    state: &str,
    reason: Option<&str>,
    detail: Option<&str>,
    decided_head_sha: Option<&str>,
) {
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .status(state)
            .approved_head_sha("abc1234")
            .maybe_reason(reason)
            .maybe_detail(detail)
            .maybe_decided_head_sha(decided_head_sha)
            .requested_at("1")
            .build(),
    );
}

#[test]
fn green_pr_checks_with_queue_rejected_ci_and_no_or_lapsed_intent_reports_queue_failure() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.ci_required_state = Some("success".into());
    block(
        &mut task,
        "queue_rejected_ci",
        "human",
        "Merge queue rejected due to failing checks",
        "Your action: fix the failing checks and merge again.",
    );

    let no_intent = resolve(&task, None);
    assert_eq!(no_intent.summary, "Merge: needs attention");
    assert_eq!(no_intent.tone, "attention");
    assert!(no_intent.detail.contains("Merge queue rejected due to failing checks"));
    assert!(
        no_intent
            .detail
            .contains("Open the pull request to inspect the failing checks")
    );

    intent_with(
        &mut task,
        "lapsed",
        Some(MERGE_INTENT_REASON_ATTEMPT_ENDED),
        Some("Merge again to retry: the merge at abc1234 did not complete and the PR is unchanged."),
        Some("abc1234"),
    );
    let lapsed = resolve(&task, None);
    assert_eq!(lapsed.summary, "Merge: needs attention");
    assert_eq!(lapsed.tone, "attention");
    assert!(lapsed.detail.contains("Merge queue rejected due to failing checks"));
    assert!(
        lapsed
            .detail
            .contains("Open the pull request to inspect the failing checks")
    );
}

#[test]
fn ended_intent_producer_strings_omit_commit_ids_raw_errors_and_queue_codes() {
    let cases = [
        (
            "needs_review",
            MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            "Review before merging again: the PR changed beyond what the automatic fixes account for (abc1234 → def5678).",
            "Merge: review needed",
        ),
        (
            "lapsed",
            MERGE_INTENT_REASON_ATTEMPT_ENDED,
            "Merge again to retry: the merge at abc1234 did not complete and the PR is unchanged.",
            "Merge: request ended",
        ),
        (
            "lapsed",
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            "Merge again when ready: GitHub refused the automatic merge at abc1234 (GraphQL: pull request is not mergeable).",
            "Merge: paused",
        ),
        (
            "lapsed",
            MERGE_INTENT_REASON_REMERGE_UNANSWERED,
            "Merge again when ready: GitHub did not answer 3 automatic requests to merge at abc1234 (HTTP 502 Bad Gateway).",
            "Merge: paused",
        ),
        (
            "lapsed",
            MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
            "Merge again when ready: the PR was removed from the merge queue (FAILED_CHECKS).",
            "Merge: removed from queue",
        ),
    ];

    for (status, reason, raw_detail, expected_summary) in cases {
        for with_blocking in [false, true] {
            let mut task = card();
            intent_with(&mut task, status, Some(reason), Some(raw_detail), Some("abc1234"));
            if with_blocking {
                block(
                    &mut task,
                    "merge_blocked",
                    "human",
                    raw_detail,
                    "Your action: review the pull request and merge again.",
                );
            }
            let result = resolve(&task, None);
            assert_eq!(result.summary, expected_summary, "{reason} blocking={with_blocking}");
            for forbidden in [
                "abc1234",
                "def5678",
                "GraphQL",
                "HTTP 502",
                "FAILED_CHECKS",
                "Merge again to retry:",
                "Merge again when ready:",
                "Review before merging",
                "Your action:",
            ] {
                assert!(
                    !result.detail.contains(forbidden),
                    "{reason} blocking={with_blocking}: leaked {forbidden:?} in {:?}",
                    result.detail
                );
            }
            for line in result.detail.lines() {
                let first = line.chars().next().unwrap();
                assert!(
                    first.is_uppercase(),
                    "{reason} blocking={with_blocking}: line not capitalized: {line:?}"
                );
            }
        }
    }
}

#[test]
fn needs_review_pauses_choose_coherent_summary_and_single_action() {
    let cases = [
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: GitHub has not finished checking mergeability.",
            "Merge: paused",
            "checking whether the pull request can merge",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: This PR needs an approving review before it can merge.",
            "Merge: approval required",
            "approving review",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: automatic PR repairs are disabled. Fix the PR, then merge again.",
            "Merge: paused",
            "repairs are disabled",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: GitHub still reports pending checks after they passed. Check the PR on GitHub, then merge again.",
            "Merge: paused",
            "still reports pending checks",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_OWNER_DECLINED),
            "Merge paused: left in review by the repo owner. Merge again when ready.",
            "Merge: paused",
            "chose to leave this pull request in review",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_REFUSED),
            "Merge paused: GitHub kept refusing this merge. Check the PR on GitHub, then merge again.",
            "Merge: paused",
            "kept refusing this merge",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_REFUSED),
            "Merge paused: This PR is closed and cannot be merged.",
            "Merge: paused",
            "closed and cannot be merged",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_REFUSED),
            "Merge paused: GitHub did not allow this PR to merge; check your sign-in and repository permissions.",
            "Merge: paused",
            "repository permissions",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_REFUSED),
            "Merge paused: GitHub’s branch rules are blocking this PR; check its merge requirements on GitHub.",
            "Merge: paused",
            "branch rules are blocking",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_REFUSED),
            "Merge paused: This PR cannot be squash merged; enable squash merging in the repository settings and try again.",
            "Merge: paused",
            "Enable squash merging",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: something nobody has seen before.",
            "Merge: paused",
            "request is paused",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge cancelled: conflict resolution was stopped manually.",
            "Merge: paused",
            "Conflict resolution was stopped manually.",
        ),
        (
            Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
            "Merge paused: the CI-fix budget is spent and required checks still fail. Review the failing checks before merging again.",
            "Merge: paused",
            "Automatic CI repairs reached their limit",
        ),
        (
            Some(MERGE_INTENT_REASON_REMERGE_LIMIT),
            "Review before merging again: the merge was requested again automatically 3 times on the same head and has not completed.",
            "Merge: paused",
            "retried the merge automatically",
        ),
    ];

    for (reason, raw_detail, expected_summary, expected_fragment) in cases {
        let mut task = card();
        intent_with(&mut task, "needs_review", reason, Some(raw_detail), Some("abc1234"));
        let result = resolve(&task, None);
        assert_eq!(result.summary, expected_summary, "{raw_detail}");
        assert!(
            result.detail.contains(expected_fragment),
            "{raw_detail}: got {:?}",
            result.detail
        );
        assert!(
            !result.detail.contains("Review these changes"),
            "{raw_detail}: unexpectedly appended review instruction in {:?}",
            result.detail
        );
        assert!(
            !result.detail.contains("Merge paused:") && !result.detail.contains("Merge cancelled:"),
            "{raw_detail}: kept raw prefix in {:?}",
            result.detail
        );
        assert!(
            result.detail.matches("merge again").count() <= 1,
            "{raw_detail}: emitted duplicate merge-again instructions in {:?}",
            result.detail
        );
    }
}

#[test]
fn required_human_approval_is_shown_with_and_without_active_request() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.review_required_state = Some("required".into());
    task.review_required_detail = Some(r#"["alice","bob"]"#.into());

    let unrequested = resolve(&task, None);
    assert_eq!(unrequested.summary, "Merge: approval required");
    assert_eq!(unrequested.tone, "attention");
    assert!(unrequested.detail.contains("alice, bob"));
    assert!(unrequested.detail.contains("request the merge when ready"));

    intent(&mut task, "active", None);
    let requested = resolve(&task, None);
    assert_eq!(requested.summary, "Merge: approval required");
    assert_eq!(requested.tone, "attention");
    assert!(requested.detail.contains("alice, bob"));
    assert!(
        requested
            .detail
            .contains("remains active and will continue once approved")
    );

    task.review_required_detail = None;
    let unnamed = resolve(&task, None);
    assert_eq!(unnamed.summary, "Merge: approval required");
    assert!(unnamed.detail.contains("approving review"));
}

#[test]
fn stale_ended_intent_covered_by_newer_clean_review_falls_through_to_current_state() {
    for status in ["needs_review", "lapsed"] {
        let mut task = card();
        task.pr_mergeable_state = Some("mergeable".into());
        task.last_reviewed_sha = Some("new5678".into());
        task.ai_review_state = Some(crate::AI_REVIEW_STATE_REVIEWED_ALL_CLEAR.into());
        intent_with(
            &mut task,
            status,
            Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION),
            Some("Review before merging again: the PR changed without an automatic fix (old0000 → old1234)."),
            Some("old1234"),
        );

        let result = resolve(&task, None);
        assert_eq!(
            result.summary, "Merge: no conflicts",
            "status={status} should be suppressed when newer head has clean review"
        );

        // Control: when the newer head has not been reviewed yet, keep the ended intent.
        task.ai_review_state = Some("stale".into());
        let unsuppressed = resolve(&task, None);
        assert_ne!(
            unsuppressed.summary, "Merge: no conflicts",
            "status={status} should stay visible while newer head is unreviewed"
        );
    }
}

/// A card whose intent holds a persisted structured review for head
/// `repaired`, with the backing rows `attach` reads.
fn card_with_persisted_review(review: &boss_protocol::MergeRepairReview) -> (crate::WorkDb, Task) {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Product")
                .repo_remote_url("https://github.com/example/repo.git")
                .build(),
        )
        .unwrap();
    let mut task = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id)
                .name("Change")
                .description("")
                .build(),
        )
        .unwrap();
    task.status = TaskStatus::InReview;
    task.pr_url = Some("https://github.com/example/repo/pull/42".into());
    intent(&mut task, "active", Some("Review before merging: raw model text"));
    let task_intent = task.merge_intent.as_mut().unwrap();
    task_intent.work_item_id = task.id.clone();
    task_intent.reason = Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION.into());
    task_intent.decided_head_sha = Some("repaired".into());
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO merge_intents(id, work_item_id, pr_url, status, decided_head_sha, created_at)
            VALUES ('request', ?1, 'https://github.com/example/repo/pull/42', 'active', 'repaired', '1')",
            [&task.id],
        )
        .unwrap();
    db.claim_merge_repair_review("request", "repaired").unwrap();
    db.hold_merge_intent_after_structured_review("request", "repaired", review)
        .unwrap();
    (db, task)
}

#[test]
fn persisted_review_does_not_replace_running_revision_wording() {
    let item = boss_protocol::MergeRepairReviewItem {
        file: "src/retry.rs".into(),
        description: "Allows previously rejected requests".into(),
    };
    // With and without per-file items: the latter also reaches the
    // conflict-file enrichment pass.
    for items in [vec![item], Vec::new()] {
        let review = boss_protocol::MergeRepairReview {
            primary_concern: Some("The fix changes retry behavior.".into()),
            summary: "The conflict fix needs your review.".into(),
            items,
            detail: "Full comparison.".into(),
        };
        let (db, mut task) = card_with_persisted_review(&review);
        let task_intent = task.merge_intent.as_mut().unwrap();
        task_intent.status = MERGE_INTENT_NEEDS_REVIEW.into();
        task.has_in_progress_revision = true;
        task.merge_revision_work = Some("Rebase onto main is running".into());
        let mut tasks = vec![task];
        attach(&db.connect().unwrap(), &mut tasks, &mut [], &HashMap::new());
        let status = tasks[0].merge_popover_status.as_ref().unwrap();
        assert_eq!(status.summary, "Merge: request ended");
        assert!(
            status.detail.contains("Rebase onto main is running"),
            "{}",
            status.detail
        );
        assert_eq!(
            status.repair_review.as_ref().unwrap().detail,
            "Full comparison.",
            "the persisted review still backs the disclosure"
        );
    }
}

#[test]
fn persisted_review_payload_is_bound_to_the_reviewed_head() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Product")
                .repo_remote_url("https://github.com/example/repo.git")
                .build(),
        )
        .unwrap();
    let mut task = db
        .create_chore(
            boss_protocol::CreateChoreInput::builder()
                .product_id(product.id)
                .name("Change")
                .description("")
                .build(),
        )
        .unwrap();
    task.status = TaskStatus::InReview;
    task.pr_url = Some("https://github.com/example/repo/pull/42".into());
    intent(&mut task, "active", Some("Review before merging: raw model text"));
    let task_intent = task.merge_intent.as_mut().unwrap();
    task_intent.work_item_id = task.id.clone();
    task_intent.reason = Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION.into());
    task_intent.decided_head_sha = Some("repaired".into());
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO merge_intents(id, work_item_id, pr_url, status, decided_head_sha, created_at)
        VALUES ('request', ?1, 'https://github.com/example/repo/pull/42', 'active', 'repaired', '1')",
        [&task.id],
    )
    .unwrap();
    drop(conn);
    db.claim_merge_repair_review("request", "repaired").unwrap();
    let review = boss_protocol::MergeRepairReview {
        primary_concern: Some("The fix allows requests that the approved changes rejected.".into()),
        summary: "The conflict fix changed behavior in 20 files and needs your review before merging.".into(),
        items: (0..20)
            .map(|i| boss_protocol::MergeRepairReviewItem {
                file: format!("src/feature_{i}.rs"),
                description: "Allows previously rejected requests".into(),
            })
            .collect(),
        detail: "é".repeat(4000),
    };
    db.hold_merge_intent_after_structured_review("request", "repaired", &review)
        .unwrap();
    let (status, reason, stored): (String, Option<String>, String) = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status, reason, detail FROM merge_intents WHERE id = ?1",
            ["request"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, boss_protocol::MERGE_INTENT_ACTIVE);
    assert_eq!(reason.as_deref(), Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION));
    assert_eq!(stored, format!("Review before merging: {}", review.summary));
    assert!(!stored.contains(&"é".repeat(400)));
    let decision_chores: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks
             WHERE created_via LIKE ?1 AND status = 'blocked'",
            [format!("merge_intent:decision:{}:%", task.id)],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(decision_chores, 1);
    let mut tasks = vec![task];
    attach(&db.connect().unwrap(), &mut tasks, &mut [], &HashMap::new());
    let payload = serde_json::to_value(tasks[0].merge_popover_status.as_ref().unwrap()).unwrap();
    assert_eq!(
        payload["detail"],
        format!("{REPAIR_UNCONFIRMED}\nOpen the pull request to inspect the changes, then request the merge again.")
    );
    assert_eq!(payload["repair_review"]["items"].as_array().unwrap().len(), 20);
    assert_eq!(payload["repair_review"]["items"][0]["file"], "src/feature_0.rs");
    assert_eq!(payload["repair_review"]["detail"], review.detail);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET decided_head_sha = 'newer' WHERE id = 'request'",
            [],
        )
        .unwrap();
    db.claim_merge_repair_review("request", "newer").unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET detail = ?1 WHERE intent_id = 'request' AND head_sha = 'newer'",
            [serde_json::to_string(&review).unwrap()],
        )
        .unwrap();
    attach(&db.connect().unwrap(), &mut tasks, &mut [], &HashMap::new());
    assert!(
        tasks[0]
            .merge_popover_status
            .as_ref()
            .unwrap()
            .repair_review
            .as_ref()
            .unwrap()
            .items
            .is_empty()
    );
}

#[test]
fn persisted_legacy_review_with_raw_model_output_is_sanitized_on_read() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let mut task = card();
    intent(&mut task, "needs_review", Some("Review before merging: generic"));
    task.merge_intent.as_mut().unwrap().decided_head_sha = Some("repaired".into());
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO merge_intents(id, work_item_id, pr_url, status, decided_head_sha, created_at)
        VALUES ('request', 'card', 'https://github.com/example/repo/pull/42', 'active', 'repaired', '1')",
        [],
    )
    .unwrap();
    drop(conn);
    db.claim_merge_repair_review("request", "repaired").unwrap();
    let legacy = serde_json::json!({
        "summary": "The conflict fix needs your review before merging.",
        "primary_concern": "Unvalidated model reply: {\"decision\":\"needs_review\",\"verdict\":\"secret raw reply\"}",
        "items": [],
        "detail": "Repair review must use short descriptions. Unvalidated model reply: {\"decision\":\"needs_review\",\"verdict\":\"secret raw reply\"}",
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET detail = ?1 WHERE intent_id = 'request' AND head_sha = 'repaired'",
            [legacy.to_string()],
        )
        .unwrap();
    let mut tasks = vec![task];
    attach(&db.connect().unwrap(), &mut tasks, &mut [], &HashMap::new());
    let status = tasks[0].merge_popover_status.as_ref().unwrap();
    let wire = serde_json::to_string(status).unwrap();
    assert!(wire.contains("could not produce a usable result"));
    assert!(!wire.contains("Unvalidated model"));
    assert!(!wire.contains("secret raw reply"));
    assert!(!wire.contains("decision"));
}

#[test]
fn unclassified_review_does_not_claim_a_conflict_fix() {
    let mut task = card();
    let detail = "The branch changed outside the automatic repair.";
    intent(&mut task, "needs_review", Some(detail));
    let result = resolve(&task, None);
    assert_eq!(
        result.detail,
        format!("{REPAIR_UNCONFIRMED}\nOpen the pull request to inspect the changes, then request the merge again.")
    );
    let review = result.repair_review.unwrap();
    assert_eq!(review.primary_concern.as_deref(), Some(detail));
    assert!(review.detail.is_empty(), "{}", review.detail);
}

#[test]
fn unspecified_review_again_cause_is_neutral_and_actionable() {
    let mut task = card();
    intent(
        &mut task,
        "needs_review",
        Some("Review before merging again: an automatic CI fix changed the PR"),
    );
    let result = resolve(&task, None);
    assert_eq!(
        result.repair_review.unwrap().summary,
        "The latest changes need your review before merging."
    );
    assert!(
        result
            .detail
            .contains("Open the pull request to inspect the changes, then request the merge again.")
    );
}

#[test]
fn ended_merge_request_with_running_review_revision_is_in_progress() {
    let mut task = card();
    intent_with(
        &mut task,
        "invalidated",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
        None,
    );
    task.has_in_progress_revision = true;
    task.merge_revision_work = Some("PR #4361 review: 2 finding(s) is running".into());
    task.ai_review_state = Some("reviewed_with_findings".into());
    block(
        &mut task,
        "merge_paused",
        "boss",
        "Merge request paused: the automatic review asked for changes after the merge was requested.",
        "Nothing for you to do yet: PR #4361 review: 2 finding(s) is running; it will be re-reviewed, then request the merge again.",
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: request ended");
    assert_eq!(result.tone, "progress");
    assert!(disclosure_text(&result).contains("automatic review asked for changes"));
    assert!(result.detail.contains("PR #4361 review: 2 finding(s)"));
    assert!(result.detail.contains("is running"));
    assert!(!result.detail.contains("Review the updated pull request"));
    assert!(!result.detail.contains("Your action"));
}

#[test]
fn ended_merge_request_with_in_flight_signal_and_no_slice_flag_is_in_progress() {
    let mut task = card();
    intent_with(
        &mut task,
        "needs_review",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
        None,
    );
    task.has_in_progress_revision = false;
    task.merge_revision_work = Some("Rebase onto main is running".into());
    block(
        &mut task,
        "merge_paused",
        "boss",
        "Merge request paused: the automatic review asked for changes after the merge was requested.",
        "Nothing for you to do yet: Rebase onto main is running; it will be re-reviewed, then request the merge again.",
    );
    let result = resolve(&task, None);
    assert_eq!(result.tone, "progress");
    assert!(result.detail.contains("Rebase onto main"));
}

#[test]
fn ended_merge_request_without_running_revision_stays_actionable() {
    let mut task = card();
    intent_with(
        &mut task,
        "invalidated",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some(
            "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.",
        ),
        None,
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: request ended");
    assert_eq!(result.tone, "attention");
    assert!(disclosure_text(&result).contains("automatic review asked for changes"));
    assert!(result.detail.contains("request the merge again"));
}

#[test]
fn resolving_conflict_stays_in_progress() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.merge_queue_state = Some("resolving_conflicts".into());
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: resolving conflicts");
    assert_eq!(result.tone, "progress");
}

#[test]
fn ended_rereview_keeps_dispatch_and_quota_holds_actionable() {
    for intent_status in ["invalidated", "needs_review"] {
        let mut task = card();
        intent_with(
            &mut task,
            intent_status,
            Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
            Some("A revision ended the request."),
            None,
        );
        task.ai_review_state = Some("review_queued".into());
        block(
            &mut task,
            "merge_paused",
            "boss",
            "Waiting for AI re-review",
            "Nothing for you to do yet: AI review is queued.",
        );
        for (reason, label, action) in [
            ("dispatch_paused", "Dispatch is paused", "Resume dispatch"),
            (
                "driver_quota",
                "Provider quota exhausted",
                "The review starts when provider quota is available.",
            ),
        ] {
            let runtime = TaskRuntime::builder()
                .work_item_id("card")
                .dispatch_wait_reason(reason)
                .dispatch_wait_label(label)
                .build();
            let result = resolve(&task, Some(&runtime));
            assert_eq!(result.tone, "attention");
            assert_eq!(result.summary, "Merge: AI review has not started");
            assert!(result.detail.contains(action));
        }
    }
}

#[test]
fn unrelated_revision_does_not_hide_stopped_conflict() {
    let mut task = card();
    intent_with(
        &mut task,
        "invalidated",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("A revision ended the request."),
        None,
    );
    task.has_in_progress_revision = true;
    task.merge_revision_work = Some("Update docs is running".into());
    task.pr_mergeable_state = Some("conflicting".into());
    block(
        &mut task,
        "conflict",
        "human",
        "Conflict resolution stopped",
        "Your action: request merge to retry the conflict fix.",
    );
    task.merge_blocking_state.as_mut().unwrap().conflict_fix_failed = true;
    let result = resolve(&task, None);
    assert_eq!(result.tone, "attention");
    assert_eq!(result.summary, "Merge: conflict fix failed");
    assert_eq!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
}

#[test]
fn ci_fix_keeps_queue_rejection_in_progress_without_copying_human_action() {
    let mut task = card();
    intent_with(
        &mut task,
        "invalidated",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("A revision ended the request."),
        None,
    );
    task.merge_revision_work = Some("Fix CI is running".into());
    block(
        &mut task,
        "queue_rejected_ci",
        "human",
        "Checks failed",
        "Your action: fix failing checks.",
    );
    let result = resolve(&task, None);
    assert_eq!(result.tone, "progress");
    assert!(result.detail.contains("Fix CI is running"));
    assert!(!result.detail.contains("Your action"));
}

#[test]
fn current_findings_do_not_replace_the_recorded_end_reason_or_required_action() {
    for (reason, cause, action) in [
        (MERGE_INTENT_REASON_PARKED, "parked", "Unpark"),
        (MERGE_INTENT_REASON_BLOCKED, "blocked", "Resolve the item"),
        (
            MERGE_INTENT_REASON_CHANGES_REQUESTED,
            "reviewer requested changes",
            "Address",
        ),
        (
            MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
            "removed from the merge queue",
            "Check why",
        ),
        (
            MERGE_INTENT_REASON_REMERGE_REFUSED,
            "GitHub refused",
            "Open the pull request",
        ),
    ] {
        let mut task = card();
        if reason == MERGE_INTENT_REASON_PARKED {
            task.parked_at = Some("2026-01-01T00:00:00Z".into());
        } else if reason == MERGE_INTENT_REASON_BLOCKED {
            task.status = TaskStatus::Blocked;
        }
        intent_with(&mut task, "invalidated", Some(reason), None, None);
        if reason == MERGE_INTENT_REASON_BLOCKED {
            task.blocked_reason = Some("owner_question".into());
        }
        task.ai_review_state = Some("reviewed_with_findings".into());
        task.merge_revision_work = Some("Fix CI is running".into());
        let result = resolve(&task, None);
        assert_eq!(result.tone, "attention");
        assert!(result.detail.contains(cause), "{}", result.detail);
        assert!(result.detail.contains(action), "{}", result.detail);
        assert!(!result.detail.contains("automatic review asked"));
        assert!(!result.detail.contains("Nothing for you to do yet"));
    }
}

#[test]
fn needs_review_without_revision_retains_review_action_after_holds_clear() {
    let mut task = card();
    intent_with(
        &mut task,
        "needs_review",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("A revision ended the request."),
        None,
    );
    task.ai_review_state = Some("review_queued".into());
    block(
        &mut task,
        "merge_blocked",
        "human",
        "Review needed",
        "Your action: review the result.",
    );
    let result = resolve(&task, None);
    assert_eq!(result.tone, "attention");
    assert!(result.detail.contains("Review the updated pull request"));
}

fn invalidated_card() -> Task {
    let mut task = card();
    intent_with(
        &mut task,
        "invalidated",
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION),
        Some("A revision ended the request."),
        None,
    );
    block(
        &mut task,
        "merge_blocked",
        "human",
        "Merge request ended",
        "Your action: review the result, then merge again.",
    );
    task
}

#[test]
fn invalidated_request_does_not_hide_a_conflicting_pr() {
    let mut task = invalidated_card();
    task.pr_mergeable_state = Some("conflicting".into());
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: conflict needs attention");
    assert_eq!(result.tone, "attention");
}

#[test]
fn invalidated_request_does_not_hide_a_blocked_revision() {
    let mut task = invalidated_card();
    task.has_in_progress_revision = true;
    task.in_revision_blocked_only = true;
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: changes need attention");
    assert_eq!(result.tone, "attention");
}

#[test]
fn invalidated_request_does_not_hide_automatic_check_recovery() {
    let mut task = invalidated_card();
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
    let retrying = resolve(&task, None);
    assert_eq!(retrying.summary, "Merge: retrying checks");
    assert_eq!(retrying.tone, "progress");

    task.ci_failure_classifications.clear();
    task.merge_queue_detail = Some(r#"{"source":"ci_repair"}"#.into());
    let repairing = resolve(&task, None);
    assert_eq!(repairing.summary, "Merge: repairing checks");
    assert_eq!(repairing.tone, "progress");
}

#[test]
fn invalidated_request_does_not_hide_current_check_or_review_failures() {
    let mut task = invalidated_card();
    task.ci_required_state = Some("fail".into());
    assert_eq!(resolve(&task, None).summary, "Merge: checks failed");

    task.ci_required_state = None;
    task.review_required_state = Some("changes_requested".into());
    assert_eq!(resolve(&task, None).summary, "Merge: changes requested");

    task.review_required_state = None;
    task.review_blocked_category = Some("review_gave_up".into());
    assert_eq!(resolve(&task, None).summary, "Merge: AI review needs attention");
}

#[test]
fn ended_request_does_not_hide_a_hold_on_an_unreviewed_head() {
    let runtime = TaskRuntime::builder()
        .work_item_id("card")
        .dispatch_wait_reason("dispatch_paused")
        .dispatch_wait_label("Dispatch is paused")
        .build();
    for review_state in ["stale", "not_reviewed"] {
        let mut task = invalidated_card();
        task.ai_review_state = Some(review_state.into());
        let result = resolve(&task, Some(&runtime));
        assert_eq!(result.summary, "Merge: AI review has not started", "{review_state}");
    }
}

#[test]
fn legacy_invalid_model_output_never_reaches_merge_ui() {
    for raw in [
        r#"Repair review must use short per-file descriptions and valid file paths. Unvalidated model reply: decision=needs_review, {"decision":"needs_review","verdict":"secret raw reply"}"#,
        r#"tool input did not match the expected schema. Unvalidated model output: {"decision":"needs_review"}"#,
    ] {
        let mut task = card();
        intent(
            &mut task,
            "needs_review",
            Some(&format!("Review before merging: {raw}")),
        );
        let result = resolve(&task, None);
        let wire = serde_json::to_string(&result).unwrap();
        assert!(disclosure_text(&result).contains("could not produce a usable result"));
        assert!(disclosure_text(&result).contains("Merging is paused"));
        assert!(!wire.contains("Unvalidated model"));
        assert!(!wire.contains("secret raw reply"));
        assert!(!wire.contains("decision"));
    }
}

#[test]
fn conflict_and_blocked_states_identify_the_failure_and_where_to_look() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.blocked_reason = Some("merge_conflict".into());
    task.blocked_detail = Some("Both branches changed src/enrollment.rs enrollment rules.".into());
    let result = resolve(&task, None);
    assert!(disclosure_text(&result).contains("src/enrollment.rs"));
    assert!(result.detail.contains("Request merge so Boss can resolve the conflict"));
    assert!(!result.detail.contains("conflict list"));
    assert!(!result.detail.contains("compare both versions"));
    task.pr_mergeable_state = Some("mergeable".into());
    task.status = TaskStatus::Blocked;
    intent(&mut task, "invalidated", None);
    task.merge_intent.as_mut().unwrap().reason = Some(MERGE_INTENT_REASON_BLOCKED.into());
    task.blocked_detail = Some("The repair needs a decision about enrollment rules.".into());
    let result = resolve(&task, None);
    assert!(disclosure_text(&result).contains("decision about enrollment rules"));
    assert!(result.detail.contains("Resolve the item"));
    assert!(result.detail.contains("see Details"));
    assert!(result.detail.contains("then request the merge again"));
}

#[test]
fn blocked_and_failed_repairs_preserve_the_specific_reason() {
    let mut task = card();
    task.has_in_progress_revision = true;
    task.in_revision_blocked_only = true;
    task.in_progress_revision_status = Some(Box::new(
        boss_protocol::StatusReasonSummary::builder()
            .tone("attention")
            .summary("A choice is needed")
            .detail("Choose whether src/enrollment.rs keeps the new enrollment rule.")
            .build(),
    ));
    let result = resolve(&task, None);
    assert!(disclosure_text(&result).contains("src/enrollment.rs"));
    assert!(result.detail.contains("Open the blocked revision"));
    task.has_in_progress_revision = false;
    task.merge_queue_detail =
        Some(r#"{"source":"conflict_resolution","paused_label":"Automatic conflict resolution failed."}"#.into());
    task.blocked_reason = Some("merge_conflict".into());
    task.blocked_detail = Some("The two enrollment rules in src/enrollment.rs could not be reconciled.".into());
    let result = resolve(&task, None);
    assert!(result.detail.contains("automatic conflict fix stopped"));
    assert!(disclosure_text(&result).contains("src/enrollment.rs could not be reconciled"));
    assert!(result.detail.contains("Request merge to retry the conflict fix"));
    assert!(!result.detail.contains("Open the conflict revision"));
}

#[test]
fn conflict_messages_do_not_reuse_unrelated_block_details() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.blocked_reason = Some("ci_failure".into());
    task.blocked_detail = Some("An earlier check could not download its dependencies.".into());
    assert!(!resolve(&task, None).detail.contains("download"));
    task.merge_queue_detail =
        Some(r#"{"source":"conflict_resolution","paused_label":"Automatic conflict resolution failed."}"#.into());
    assert!(!resolve(&task, None).detail.contains("download"));
}

#[test]
fn review_fix_hold_and_minor_continuation_popovers_are_clear() {
    let mut held = card();
    held.has_in_progress_revision = true;
    intent_with(
        &mut held,
        "active",
        Some(boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX),
        Some("Merge requested: waiting for automatic review fix"),
        None,
    );
    let result = resolve(&held, None);
    assert_eq!(result.summary, "Merge: held for review fix");
    assert_eq!(result.tone, "progress");
    assert!(result.detail.contains("continue automatically if the fix is minor"));

    held.has_in_progress_revision = false;
    held.ci_required_state = Some("in_progress".into());
    let waiting_ci = resolve(&held, None);
    assert_eq!(waiting_ci.summary, "Merge: waiting for checks");
    assert_eq!(waiting_ci.tone, "progress");
    assert!(waiting_ci.detail.contains("after the review fix"));

    let mut continued = card();
    continued.merge_queue_state = Some("queued".into());
    intent_with(
        &mut continued,
        "active",
        None,
        Some("Merge continued: the review fix was minor — Clarified the retry wording in `client.rs`."),
        None,
    );
    let queued = resolve(&continued, None);
    assert_eq!(queued.summary, "Merge: in queue");
    assert_eq!(queued.tone, "progress");
    assert!(disclosure_text(&queued).contains("Merge continued: the review fix was minor"));
    assert!(disclosure_text(&queued).contains("Clarified the retry wording"));

    continued.merge_queue_state = None;
    let active = resolve(&continued, None);
    assert_eq!(active.summary, "Merge: continued");
    assert_eq!(active.tone, "progress");
    assert!(disclosure_text(&active).contains("Merge continued: the review fix was minor"));
}

#[test]
fn review_guidance_uses_stored_kind_even_when_summary_mentions_another_kind() {
    let review = boss_protocol::MergeRepairReview::fallback("The conflict repair mentions a review fix.");
    let conflict = review_status_for_kind(&card(), review, false);
    assert!(conflict.detail.contains(REPAIR_UNCONFIRMED));
    let review = boss_protocol::MergeRepairReview::fallback("The updated changes need attention.");
    let finding = review_status_for_kind(&card(), review, true);
    assert!(finding.detail.contains("automatic review fix"));
    assert!(!finding.detail.contains(REPAIR_UNCONFIRMED));
}

#[test]
fn attach_does_not_show_a_raw_comparison_failure_from_a_persisted_fallback_review() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore(&db, &product.id, "Uncomparable fix");
    let pr = "https://github.com/example/repo/pull/42";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'repaired999',
             last_reviewed_sha = 'approved000',
             ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            rusqlite::params![&chore.id, pr],
        )
        .unwrap();
    let request = db.record_merge_intent(&chore.id, pr, Some("approved000")).unwrap();
    db.claim_merge_repair_review(&request.id, "repaired999").unwrap();
    let raw = "no complete text patch for packages/contracts/src/lesson-plan.ts";
    let review = boss_protocol::MergeRepairReview::fallback(raw);
    db.hold_merge_intent_after_structured_review(&request.id, "repaired999", &review)
        .unwrap();

    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let status = card.merge_popover_status.unwrap();
    assert_eq!(status.summary, "Merge: review needed");
    assert!(
        !status.detail.contains("no complete text patch"),
        "popover detail leaked the comparison failure: {}",
        status.detail
    );
    assert!(
        status.detail.contains(REPAIR_UNCONFIRMED),
        "popover should lead with the unconfirmed-fix sentence: {}",
        status.detail
    );
    let persisted = status.repair_review.as_ref().unwrap();
    assert!(
        !persisted
            .primary_concern
            .as_deref()
            .unwrap()
            .contains("no complete text patch")
    );
    assert!(
        persisted.detail.contains("no complete text patch"),
        "the persisted review keeps the comparison failure: {}",
        persisted.detail
    );
}

#[test]
fn skipped_noop_review_baseline_never_suppresses_current_head_repair_review() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore(&db, &product.id, "Conflict repair card");
    let pr = "https://github.com/example/repo/pull/4494";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'repaired999',
             last_reviewed_sha = 'approved000', review_cycle = 1,
             ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            rusqlite::params![&chore.id, pr],
        )
        .unwrap();
    let impl_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    let review_exec = db
        .create_execution(
            crate::CreateExecutionInput::builder()
                .work_item_id(&chore.id)
                .kind(boss_protocol::ExecutionKind::PrReview)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        crate::WorkDb::insert_review_verdict_in_tx(
            &tx,
            &review_exec.id,
            &chore.id,
            &crate::ReviewVerdictInput {
                head_sha: Some("approved000".into()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
        tx.commit().unwrap();
    }
    db.record_settled_review_skip(
        &impl_exec.id,
        &chore.id,
        Some("repaired999"),
        crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        Some("approved000"),
        None,
    )
    .unwrap();

    let request = db.record_merge_intent(&chore.id, pr, Some("approved000")).unwrap();
    db.claim_merge_repair_review(&request.id, "repaired999").unwrap();
    let review = boss_protocol::MergeRepairReview {
        summary: "The conflict fix changed admission logic in 2 files.".into(),
        primary_concern: Some("The conflict fix drops the provider admission gate.".into()),
        items: vec![
            boss_protocol::MergeRepairReviewItem {
                file: "tools/boss/engine/core/src/admission.rs".into(),
                description: "Skips admission check when retrying".into(),
            },
            boss_protocol::MergeRepairReviewItem {
                file: "tools/boss/engine/core/src/admission_tests.rs".into(),
                description: "Removes assertion on rejected retry".into(),
            },
        ],
        detail: "Compare retry admission before and after the conflict fix.".into(),
    };
    db.hold_merge_intent_after_structured_review(&request.id, "repaired999", &review)
        .unwrap();

    let tree = db.get_work_tree(&product.id).unwrap();
    let projected = tree.chores.iter().find(|c| c.id == chore.id).unwrap();
    assert_eq!(projected.ai_review_state.as_deref(), Some("reviewed_all_clear"));
    assert_eq!(projected.last_reviewed_sha.as_deref(), Some("approved000"));
    let blocking = projected.merge_blocking_state.as_ref().unwrap();
    assert!(!blocking.tooltip.to_ascii_lowercase().contains("changes above"));
    let popover = projected.merge_popover_status.as_ref().unwrap();
    assert_eq!(popover.summary, "Merge: review needed");
    assert!(disclosure_text(popover).contains("drops the provider admission gate"));
    assert!(popover.detail.contains("Open the pull request to inspect the changes"));
    assert!(!popover.detail.to_ascii_lowercase().contains("changes above"));
    let attached_review = popover.repair_review.as_ref().unwrap();
    assert_eq!(attached_review.items.len(), 2);
    assert_eq!(attached_review.items[0].file, "tools/boss/engine/core/src/admission.rs");

    // Also cover persisted needs_review intents from before standing merge holds.
    // The summary must read the stored per-file review before using intent prose.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET status = 'needs_review',
         detail = 'Review before merging: generic explanation' WHERE id = ?1",
            [&request.id],
        )
        .unwrap();
    let tree = db.get_work_tree(&product.id).unwrap();
    let projected = tree.chores.iter().find(|c| c.id == chore.id).unwrap();
    assert_eq!(
        projected.review_card_summary.as_deref(),
        Some("Review before merging: check changes in 2 files")
    );
}

#[test]
fn legacy_and_missing_detail_reviews_surface_explanation_and_conflict_files_without_referring_to_unshown_changes() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = crate::test_support::create_test_product(&db);
    let chore = crate::test_support::create_test_chore(&db, &product.id, "Legacy repair review");
    let pr = "https://github.com/example/repo/pull/4494";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'repaired999',
             last_reviewed_sha = 'approved000',
             ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            rusqlite::params![&chore.id, pr],
        )
        .unwrap();
    let request = db.record_merge_intent(&chore.id, pr, Some("approved000")).unwrap();
    db.claim_merge_repair_review(&request.id, "repaired999").unwrap();

    // Case 1: Pre-structured fallback row with oversize reason + trailing changed file list.
    let legacy_oversize = serde_json::json!({
        "summary": "The conflict fix needs your review before merging.",
        "items": [],
        "detail": "The approved and repaired patches are too large to compare automatically (1450000 bytes). (tools/boss/a.rs, tools/boss/b.rs)"
    });
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET error_class = NULL, detail = ?1 WHERE intent_id = ?2",
            rusqlite::params![legacy_oversize.to_string(), &request.id],
        )
        .unwrap();
    db.end_merge_intent(
        &request.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review before merging: The conflict fix needs your review before merging.".into()),
            decided_head_sha: Some("repaired999".into()),
        },
    )
    .unwrap();

    let card_oversize = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let status_oversize = card_oversize.merge_popover_status.unwrap();
    assert_eq!(status_oversize.summary, "Merge: review needed");
    assert!(disclosure_text(&status_oversize).contains("too large to compare automatically"));
    assert!(
        status_oversize
            .detail
            .contains("Open the pull request to inspect the changes")
    );
    assert!(!status_oversize.detail.to_ascii_lowercase().contains("changes above"));
    assert_eq!(status_oversize.repair_review.unwrap().items.len(), 2);

    // An incomplete sectioned persisted review must project without reparsing forever.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET detail = ?1 WHERE intent_id = ?2",
            rusqlite::params![
                "Review required.\n\nPrimary concern:\nThe repair changed behavior.",
                &request.id
            ],
        )
        .unwrap();
    let diagnosis = serde_json::to_string(&boss_conflict_diagnosis::ConflictDiagnosis {
        schema_version: 2,
        base_sha: "base".into(),
        head_sha: "approved000".into(),
        files: vec![boss_conflict_diagnosis::ConflictedFile {
            path: "tools/boss/engine/work-db/src/merge_popover.rs".into(),
            marker_count: Some(1),
            shape: "content".into(),
        }],
        error: None,
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions (
                id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                head_sha_before, head_sha_after, status, conflict_diagnosis, created_at, finished_at
             ) VALUES ('cr_1', ?1, ?2, ?3, 4494, 'feat', 'main', 'approved000', 'repaired999', 'succeeded', ?4, '10', '20')",
            rusqlite::params![&product.id, &chore.id, pr, diagnosis],
        )
        .unwrap();
    let incomplete_status = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap()
        .merge_popover_status
        .unwrap();
    let incomplete = incomplete_status.repair_review.as_ref().unwrap();
    assert_eq!(
        incomplete.primary_concern.as_deref(),
        Some("The repair changed behavior.")
    );
    assert_eq!(incomplete.items.len(), 1);
    assert_eq!(
        incomplete.items[0].file,
        "tools/boss/engine/work-db/src/merge_popover.rs"
    );
    assert!(disclosure_text(&incomplete_status).contains("The repair changed behavior."));
    assert!(incomplete.detail.contains("These files had merge conflicts"));
    assert!(
        incomplete_status
            .detail
            .contains("Open the pull request to inspect the changes")
    );

    // Case 2: Missing-detail legacy row (no attempt detail) with conflict_diagnosis files in conflict_resolutions.
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM merge_intent_review_attempts WHERE intent_id = ?1",
            [&request.id],
        )
        .unwrap();

    // A later applied repair for another head must not displace the exact match.
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions (id, product_id, work_item_id, pr_url, pr_number,
         head_branch, base_branch, head_sha_after, status, conflict_diagnosis, created_at)
         SELECT 'cr_other', product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                'other-head', status, REPLACE(conflict_diagnosis, 'merge_popover.rs', 'other.rs'), '999999999999'
         FROM conflict_resolutions WHERE id = 'cr_1'",
            [],
        )
        .unwrap();
    let card_enriched = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let status_enriched = card_enriched.merge_popover_status.unwrap();
    let enriched_review = status_enriched.repair_review.as_ref().unwrap();
    assert!(!enriched_review.summary.contains("without recorded file details"));
    assert!(!enriched_review.detail.contains("no file list"));
    assert_eq!(status_enriched.summary, "Merge: review needed");
    assert!(
        status_enriched
            .detail
            .contains("Open the pull request to inspect the changes")
    );
    let enriched_items = status_enriched.repair_review.unwrap().items;
    assert_eq!(enriched_items.len(), 1);
    assert_eq!(enriched_items[0].file, "tools/boss/engine/work-db/src/merge_popover.rs");

    // Case 3: Genuinely missing detail with no attempt row and no conflict_resolutions row.
    db.connect()
        .unwrap()
        .execute("DELETE FROM conflict_resolutions WHERE id IN ('cr_1', 'cr_other')", [])
        .unwrap();
    // Telemetry and unfinished repairs after the request must not supply files,
    // even when their head matches the reviewed head.
    for (source, state) in [
        ("speculative_predicted", "predicted"),
        ("manual", "deferred"),
        ("manual", "failed"),
    ] {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions (id, product_id, work_item_id, pr_url, pr_number,
             head_branch, base_branch, head_sha_after, status, event_source, conflict_diagnosis, created_at)
             VALUES (?1, ?2, ?3, ?4, 4494, 'feat', 'main', 'repaired999', ?1, ?5, ?6, '999999999999')",
                rusqlite::params![state, &product.id, &chore.id, pr, source, &diagnosis],
            )
            .unwrap();
    }
    let card_missing = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == chore.id)
        .unwrap();
    let status_missing = card_missing.merge_popover_status.unwrap();
    assert_eq!(status_missing.summary, "Merge: review needed");
    assert!(disclosure_text(&status_missing).contains("before per-file difference details were recorded"));
    assert!(!status_missing.detail.contains("Inspect the file differences below."));
    assert!(!status_missing.detail.to_ascii_lowercase().contains("changes above"));
    assert!(status_missing.repair_review.unwrap().items.is_empty());
}

#[test]
fn conflict_file_enrichment_skips_stale_heads_and_review_fix_reviews() {
    let db = crate::WorkDb::open_in_memory().unwrap();
    let product = crate::test_support::create_test_product(&db);
    let pr = "https://github.com/example/repo/pull/4575";
    let diagnosis = serde_json::to_string(&boss_conflict_diagnosis::ConflictDiagnosis {
        schema_version: 2,
        base_sha: "base".into(),
        head_sha: "approved000".into(),
        files: vec![boss_conflict_diagnosis::ConflictedFile {
            path: "stale_conflict.rs".into(),
            marker_count: Some(1),
            shape: "content".into(),
        }],
        error: None,
    })
    .unwrap();

    let seed = |name: &str| {
        let chore = crate::test_support::create_test_chore(&db, &product.id, name);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'reviewfix999',
                 last_reviewed_sha = 'approved000', ci_required_state = 'success',
                 pr_mergeable_state = 'mergeable' WHERE id = ?1",
                rusqlite::params![&chore.id, pr],
            )
            .unwrap();
        chore
    };
    let insert_stale_conflict = |chore: &Task, id: &str| {
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO conflict_resolutions (
                    id, product_id, work_item_id, pr_url, pr_number, head_branch, base_branch,
                    head_sha_before, head_sha_after, status, conflict_diagnosis, created_at, finished_at
                 ) VALUES (?1, ?2, ?3, ?4, 4575, 'feat', 'main', 'approved000', 'repair111', 'succeeded', ?5, '999999999999', '999999999999')",
                rusqlite::params![id, &product.id, &chore.id, pr, diagnosis],
            )
            .unwrap();
    };

    // The automatic conflict repair produced repair111, then a review-fix
    // commit produced the current head. The significance review ended at the
    // later head, which has no conflict-resolution row of its own.
    let stale = seed("Later non-conflict head");
    let request = db.record_merge_intent(&stale.id, pr, Some("approved000")).unwrap();
    db.claim_merge_repair_review(&request.id, "reviewfix999").unwrap();
    insert_stale_conflict(&stale, "cr_stale_head");
    db.end_merge_intent(
        &request.id,
        &crate::MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review before merging: The conflict fix needs your review before merging.".into()),
            decided_head_sha: Some("reviewfix999".into()),
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts SET detail = ?1 WHERE intent_id = ?2",
            rusqlite::params![
                "Review required.\n\nPrimary concern:\nThe repair changed behavior.",
                &request.id
            ],
        )
        .unwrap();
    let status = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == stale.id)
        .unwrap()
        .merge_popover_status
        .unwrap();
    let review = status.repair_review.as_ref().unwrap();
    assert!(review.items.is_empty());
    assert!(!status.detail.contains("stale_conflict.rs"));
    assert!(!status.detail.contains("Inspect the file differences below."));
    assert!(!status.detail.contains("Compare the updated commits"));

    // A review-fix review keeps its own kind and never inherits conflict files
    // from the repair that preceded the review-fix commit.
    let review_fix = seed("Review-fix review");
    let request = db.record_merge_intent(&review_fix.id, pr, Some("approved000")).unwrap();
    db.claim_merge_repair_review(&request.id, "reviewfix999").unwrap();
    insert_stale_conflict(&review_fix, "cr_stale_review_fix");
    db.hold_merge_intent_after_structured_review_fix(
        &request.id,
        "reviewfix999",
        &boss_protocol::MergeRepairReview::missing_detail(),
    )
    .unwrap();
    let status = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|c| c.id == review_fix.id)
        .unwrap()
        .merge_popover_status
        .unwrap();
    let review = status.repair_review.as_ref().unwrap();
    assert!(review.items.is_empty());
    assert!(!status.detail.contains("stale_conflict.rs"));
    assert!(status.detail.contains("The automatic review fix needs your review"));
    assert!(
        !status
            .detail
            .contains("The automatic conflict repair needs your review")
    );
}

#[test]
fn blocking_only_review_gate_never_emits_changes_above_copy() {
    let mut task = card();
    block(
        &mut task,
        "merge_blocked",
        "human",
        "Review before merging: The conflict fix needs your review before merging.",
        "Your action: review the changes above, then merge again.",
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: review needed");
    assert!(disclosure_text(&result).contains("before per-file difference details were recorded"));
    assert!(!result.detail.to_ascii_lowercase().contains("changes above"));
    assert!(result.repair_review.is_some());
}

#[test]
fn ended_blocked_request_follows_current_blockers_without_reactivating() {
    let mut task = card();
    task.pr_mergeable_state = Some("mergeable".into());
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("reviewed_all_clear".into());
    intent_with(&mut task, "invalidated", Some(MERGE_INTENT_REASON_BLOCKED), None, None);
    task.status = TaskStatus::Blocked;
    task.blocked_reason = Some("owner_question".into());
    task.blocked_detail = Some("Choose how to proceed.".into());
    let blocked = resolve(&task, None);
    assert_eq!(blocked.summary, "Merge: request ended");
    assert_eq!(blocked.tone, "attention");
    assert!(!blocked.request_merge);
    assert!(blocked.detail.contains("Resolve the item"));
    assert!(blocked.detail.contains("see Details"));
    assert!(blocked.detail.contains("then request the merge again"));
    assert!(disclosure_text(&blocked).contains("Choose how to proceed"));

    task.status = TaskStatus::InReview;
    task.blocked_reason = None;
    task.blocked_detail = None;
    let cleared = resolve(&task, None);
    assert_eq!(cleared.summary, "Merge: request again");
    assert_eq!(cleared.tone, "pending");
    assert!(cleared.request_merge);
    assert!(cleared.detail.contains("blocker has since been resolved"));
    assert!(!cleared.detail.contains("Unblock"));
    assert!(!task.merge_intent.as_ref().unwrap().is_active());

    // A blocked descendant still needs attention even when the root is clear.
    task.has_in_progress_revision = true;
    task.in_revision_blocked_only = true;
    assert_eq!(resolve(&task, None).tone, "attention");
    task.has_in_progress_revision = false;
    task.in_revision_blocked_only = false;
    assert_eq!(resolve(&task, None), cleared);
    task.blocked_signals.push(boss_protocol::BlockedSignal {
        work_item_id: task.id.clone(),
        created_at: "1".into(),
        reason: "owner_question".into(),
        attempt_id: None,
        cleared_at: None,
    });
    assert_eq!(resolve(&task, None).tone, "attention");
    task.blocked_signals[0].cleared_at = Some("2".into());
    assert_eq!(resolve(&task, None), cleared);
    task.merge_intent.as_mut().unwrap().decided_head_sha = Some("old-head".into());
    task.last_reviewed_sha = Some("new-head".into());
    assert_eq!(resolve_with_head(&task, None, Some("new-head")), cleared);
}

#[test]
fn legacy_plain_text_trailing_file_list_keeps_reason_in_status_detail() {
    let mut task = card();
    intent_with(
        &mut task,
        "needs_review",
        Some(boss_protocol::MERGE_INTENT_REASON_NO_DECISION),
        Some(
            "Review before merging: The approved and repaired patches are too large to compare automatically (1450000 bytes). (tools/boss/a.rs, tools/boss/b.rs)",
        ),
        Some("abc1234"),
    );
    let result = resolve(&task, None);
    assert!(
        disclosure_text(&result).contains("too large to compare automatically"),
        "{}",
        result.detail
    );
    assert!(
        !result.detail.contains("The latest changes need review."),
        "{}",
        result.detail
    );
    let review = result.repair_review.expect("structured review");
    assert_eq!(review.items.len(), 2);
    assert!(
        review
            .primary_concern
            .as_deref()
            .is_some_and(|concern| concern.contains("too large to compare automatically")),
        "{:?}",
        review.primary_concern
    );
    assert!(
        !review.detail.contains("too large to compare automatically"),
        "{}",
        review.detail
    );
}

#[test]
fn temporary_github_failure_shows_reason_and_no_manual_retry_action() {
    let mut task = card();
    task.ci_required_state = Some("success".into());
    task.ai_review_state = Some("reviewed_all_clear".into());
    let detail = "GitHub rate limit; Boss will retry automatically";
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .status("active")
            .reason("waiting_for_checks")
            .detail(detail)
            .retry_at(400)
            .requested_at("1")
            .build(),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: GitHub rate limit");
    assert!(result.detail.contains(detail));
    assert_eq!(result.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_ne!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
}

#[test]
fn resolving_conflict_emits_running_revision_id() {
    let mut task = card();
    task.pr_mergeable_state = Some("conflicting".into());
    task.merge_queue_state = Some("resolving_conflicts".into());
    task.merge_revision_work = Some("Resolve merge conflict against main is running".into());
    task.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: "resolving_conflict".into(),
        badge_label: "Resolving conflict".into(),
        status_line: "Resolving merge conflict".into(),
        tooltip: "Boss is handling this merge conflict automatically.".into(),
        next_actor: Some("boss".into()),
        next_step: Some("Boss is resolving the conflict automatically.".into()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: Some("rev-conflict-1".into()),
    }));
    let status = resolve(&task, None);
    assert_eq!(status.summary, "Merge: resolving conflicts");
    assert_eq!(status.next_actor.as_deref(), Some("boss"));
    assert_eq!(status.action, None);
    assert_eq!(status.running_revision_id.as_deref(), Some("rev-conflict-1"));
}

#[test]
fn fresh_queue_conflict_eviction_is_not_labelled_as_failed_fix_and_paused_conflict_sets_retry_flag() {
    let mut evicted = card();
    evicted.pr_mergeable_state = Some("conflicting".into());
    evicted.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: "queue_rejected_conflict".into(),
        badge_label: "Queue rejected: conflict".into(),
        status_line: "Merge queue rejected due to a merge conflict".into(),
        tooltip: "The merge queue rejected this pull request because of a merge conflict.".into(),
        next_actor: Some("human".into()),
        next_step: Some("Your action: request merge so Boss can resolve the conflict.".into()),
        popover_title: None,
        conflict_fix_failed: false,
        active_revision_id: None,
    }));
    let evicted_status = resolve(&evicted, None);
    assert_eq!(evicted_status.summary, "Merge: conflict needs attention");
    assert!(!evicted_status.retry_conflict_fix);

    let mut failed = card();
    failed.status = TaskStatus::Blocked;
    failed.blocked_reason = Some("merge_conflict".into());
    failed.pr_mergeable_state = Some("conflicting".into());
    failed.merge_blocking_state = Some(Box::new(MergeBlockingState {
        kind: "conflict".into(),
        badge_label: "Conflict — fix failed".into(),
        status_line: "Automatic conflict fix failed".into(),
        tooltip: "Automatic conflict fix failed (failed: blocked) on “Resolve conflict”.".into(),
        next_actor: Some("human".into()),
        next_step: Some("Your action: request merge to retry the conflict fix.".into()),
        popover_title: None,
        conflict_fix_failed: true,
        active_revision_id: None,
    }));
    let failed_status = resolve(&failed, None);
    assert_eq!(failed_status.summary, "Merge: conflict fix failed");
    assert!(failed_status.retry_conflict_fix);
    assert_eq!(
        failed_status.action.as_deref(),
        Some(MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );

    let mut paused = card();
    paused.pr_mergeable_state = Some("conflicting".into());
    paused.merge_queue_detail =
        Some(r#"{"source":"conflict_resolution","paused_label":"Automatic conflict resolution paused."}"#.into());
    let paused_status = resolve(&paused, None);
    assert_eq!(paused_status.summary, "Merge: paused");
    assert!(paused_status.retry_conflict_fix);
    assert_eq!(
        paused_status.action.as_deref(),
        Some(MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );
}

#[test]
fn exhausted_delta_review_reports_attention_instead_of_progress() {
    let mut task = card();
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url("https://github.com/example/repo/pull/42")
            .status("active")
            .reason(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            .detail("Automatic repair review failed after 3 batches on commit deadbeefdeadbeefdeadbeefdeadbeefdeadbeef; last batch: batch-1. Restore review after resolving the review failure.")
            .requested_at("1")
            .build(),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: automatic repair review needs attention");
    assert_eq!(result.tone, "attention");
    assert!(result.detail.contains("resolve the review failure"));
    assert!(!result.detail.contains("deadbeef"));
    assert_eq!(result.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST));
}

#[test]
fn in_progress_delta_review_still_reports_progress() {
    let mut task = card();
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url("https://github.com/example/repo/pull/42")
            .status("active")
            .reason(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            .detail(crate::merge_intent_continuation::DELTA_REVIEW_IN_PROGRESS_DETAIL)
            .requested_at("1")
            .build(),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: reviewing automatic fix");
    assert_eq!(result.tone, "progress");
    assert!(result.detail.contains("You do not need to do anything yet"));
}

#[test]
fn unresolved_delta_findings_offer_the_review_findings() {
    let mut task = card();
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url("https://github.com/example/repo/pull/42")
            .status("active")
            .reason(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            .detail("Automatic repair review found issues that were not addressed on commit deadbeefdeadbeefdeadbeefdeadbeefdeadbeef. Open the review findings and address them, then request the merge again.")
            .requested_at("1")
            .build(),
    );
    let result = resolve(&task, None);
    assert_eq!(result.summary, "Merge: review findings need attention");
    assert_eq!(result.tone, "attention");
    assert!(!result.detail.contains("deadbeef"));
    assert_eq!(
        result.action.as_deref(),
        Some(MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS)
    );
}

#[test]
fn scheduled_github_retry_reaches_the_popover() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
    let product = crate::test_support::create_test_product_named(&db, "Retry popover");
    let task = crate::test_support::create_test_chore_manual(&db, product.id, "Merge");
    let mut card = card();
    let url = card.pr_url.as_deref().unwrap();
    db.update_work_item(
        &task.id,
        boss_protocol::WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(url.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let intent = db.record_waiting_merge_intent(&task.id, url, "head").unwrap();
    for (reason, summary) in [
        ("GitHub rate limit", "Merge: GitHub rate limit"),
        ("GitHub unavailable", "Merge: GitHub unavailable"),
    ] {
        assert!(db.schedule_github_merge_retry(&intent.id, 100, 400, reason).unwrap());
        card.merge_intent = db.active_merge_intent(&task.id, url).unwrap();
        assert_eq!(card.merge_intent.as_ref().unwrap().retry_at, Some(400));
        let result = resolve(&card, None);
        assert_eq!(result.summary, summary);
        assert!(result.detail.contains("Boss will retry automatically"));
        assert_eq!(result.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    }
}

#[test]
fn a_request_held_in_merging_still_offers_the_conflict_fix_retry() {
    let held = || {
        let mut task = card();
        task.pr_mergeable_state = Some("conflicting".into());
        task.merge_queue_state = Some(crate::merge_intent_board::REQUESTED.to_owned());
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("request")
                .work_item_id("card")
                .pr_url("https://github.com/example/repo/pull/42")
                .status("active")
                .requested_at("1")
                .build(),
        );
        task
    };
    let stopped_fix = |badge: &str| {
        let mut task = held();
        task.merge_blocking_state = Some(Box::new(MergeBlockingState {
            kind: "conflict".into(),
            badge_label: badge.into(),
            status_line: badge.into(),
            tooltip: badge.into(),
            next_actor: Some("human".into()),
            next_step: Some("Your action: request merge to retry the conflict fix.".into()),
            popover_title: None,
            conflict_fix_failed: true,
            active_revision_id: None,
        }));
        task
    };
    let mut paused = held();
    paused.merge_queue_detail =
        Some(r#"{"source":"conflict_resolution","paused_label":"Automatic conflict resolution paused."}"#.into());

    for task in [
        stopped_fix("Conflict — fix failed"),
        stopped_fix("Conflict — fix stopped"),
        paused,
    ] {
        let status = resolve(&task, None);
        assert!(status.retry_conflict_fix, "{status:?}");
        assert_eq!(
            status.action.as_deref(),
            Some(MERGE_POPOVER_ACTION_REQUEST_MERGE),
            "{status:?}"
        );
    }

    let mut ordinary = held();
    ordinary.pr_mergeable_state = Some("mergeable".into());
    assert_ne!(
        resolve(&ordinary, None).action.as_deref(),
        Some(MERGE_POPOVER_ACTION_REQUEST_MERGE)
    );
}

#[test]
fn requeued_queue_detail_shows_the_failed_check_and_combines_with_a_review_fix() {
    let mut task = card();
    task.merge_queue_state = Some("queued".into());
    task.merge_queue_detail = Some(
        r#"{"queue_requeue":{"head_sha":"head","queue_commit_sha":"queue-1","status":"requeued"},"status_label":"Requeued after a merge queue CI failure: ci/test"}"#
            .into(),
    );
    let requeued = resolve(&task, None);
    assert_eq!(requeued.summary, "Merge: requeued after failure");
    assert_eq!(requeued.tone, "progress");
    assert!(requeued.detail.contains("ci/test"), "{}", requeued.detail);

    intent_with(
        &mut task,
        "active",
        None,
        Some("Merge continued: the review fix was minor — Clarified the retry wording in `client.rs`."),
        None,
    );
    let combined = resolve(&task, None);
    assert_eq!(combined.summary, "Merge: requeued after failure");
    assert!(disclosure_text(&combined).contains("Merge continued: the review fix was minor"));
    assert!(
        combined
            .detail
            .contains("Requeued after a merge queue CI failure: ci/test"),
        "{}",
        combined.detail
    );
}
