use super::*;
use boss_protocol::{TaskKind, TaskStatus};

fn requested_card() -> Task {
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
        .merge_queue_state("auto_merge_enabled")
        .ai_review_state("reviewed_all_clear")
        .build()
}

fn rendered_copy(task: &Task, summary: &str, responsibility: &str) -> MergePopoverStatus {
    rendered_copy_with_hold(task, None, summary, responsibility)
}

fn rendered_copy_with_hold(
    task: &Task,
    review_hold: Option<&TaskRuntime>,
    summary: &str,
    responsibility: &str,
) -> MergePopoverStatus {
    let status = resolve(task, review_hold);
    assert_eq!(status.summary, summary);
    assert_eq!(status.next_step.as_deref(), Some(responsibility));
    // These are the two text blocks rendered by the merge popover. The detail
    // explains progress or a concrete action; only the step assigns responsibility.
    let rendered = format!("{}\n{}", status.detail, status.next_step.as_deref().unwrap());
    assert_eq!(rendered.matches("Waiting on ").count(), 1, "{rendered}");
    assert!(!status.detail.contains("You do not need"), "{rendered}");
    assert!(!status.detail.contains("you do not need"), "{rendered}");
    assert!(!status.detail.contains("Nothing is needed"), "{rendered}");
    assert!(!status.detail.contains("before taking further action"), "{rendered}");
    assert!(!status.detail.contains("Wait for"), "{rendered}");
    status
}

#[test]
fn queued_copy_assigns_responsibility_once() {
    let mut task = requested_card();
    task.merge_queue_state = Some("queued".into());
    let status = rendered_copy(
        &task,
        "Merge: in queue",
        "Waiting on the merge queue. Nothing is needed from you.",
    );
    assert!(status.detail.contains("has been added to the merge queue"));
}

#[test]
fn checks_copy_assigns_responsibility_once() {
    let mut task = requested_card();
    task.ci_required_state = Some("in_progress".into());
    let status = rendered_copy(
        &task,
        "Merge: waiting for checks",
        "Waiting on required checks. Nothing is needed from you.",
    );
    assert!(status.detail.contains("Required checks are running"));
}

#[test]
fn review_copy_assigns_responsibility_once() {
    for review in ["reviewing", "review_queued"] {
        let mut task = requested_card();
        task.ai_review_state = Some(review.into());
        rendered_copy(
            &task,
            "Merge: waiting for AI review",
            "Waiting on Boss. Nothing is needed from you.",
        );
    }
}

#[test]
fn unstarted_review_copy_keeps_owner_responsibility() {
    for review in ["stale", "not_reviewed"] {
        let mut task = requested_card();
        task.ai_review_state = Some(review.into());
        let status = rendered_copy(&task, "Merge: AI review has not started", "Waiting on you.");
        assert!(status.detail.contains("Start AI review"));
        assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_START_REVIEW));
    }
}

#[test]
fn quota_hold_copy_assigns_responsibility_once() {
    let mut task = requested_card();
    task.ai_review_state = Some("review_queued".into());
    for (reason, label) in [
        ("driver_quota", "Waiting for driver quota reset"),
        ("provider_rate_limit", "Provider rate limit"),
    ] {
        let runtime = TaskRuntime::builder()
            .work_item_id("card")
            .dispatch_wait_reason(reason)
            .dispatch_wait_label(label)
            .build();
        let status = rendered_copy_with_hold(
            &task,
            Some(&runtime),
            "Merge: AI review has not started",
            "Waiting on the dispatch hold. Nothing is needed from you.",
        );
        assert!(status.detail.contains(label), "{}", status.detail);
        assert!(
            status
                .detail
                .contains("The review starts when provider quota is available."),
            "{}",
            status.detail
        );
    }
}

#[test]
fn cli_admission_hold_copy_assigns_responsibility_once() {
    let mut task = requested_card();
    task.ai_review_state = Some("review_queued".into());
    let runtime = TaskRuntime::builder()
        .work_item_id("card")
        .dispatch_wait_reason("driver_cli_admission")
        .dispatch_wait_label("Waiting for claude CLI admission: sign-in required")
        .build();
    let status = rendered_copy_with_hold(
        &task,
        Some(&runtime),
        "Merge: AI review has not started",
        "Waiting on Boss. Nothing is needed from you.",
    );
    assert!(status.detail.contains("sign-in required"), "{}", status.detail);
    assert!(
        status
            .detail
            .contains("The review starts once a driver's CLI is admitted."),
        "{}",
        status.detail
    );
}

#[test]
fn merging_copy_assigns_responsibility_once() {
    let status = rendered_copy(
        &requested_card(),
        "Merge: requested",
        "Waiting on Boss. Nothing is needed from you.",
    );
    assert!(status.detail.contains("Your merge request remains active"));
}

#[test]
fn review_needed_copy_keeps_owner_responsibility() {
    let mut task = requested_card();
    task.ai_review_state = Some("reviewed_with_findings".into());
    let status = rendered_copy(&task, "Merge: review findings need attention", "Waiting on you.");
    assert!(status.detail.contains("Open the review findings"));
    assert_eq!(
        status.action.as_deref(),
        Some(MERGE_POPOVER_ACTION_READ_REVIEW_FINDINGS)
    );
}

#[test]
fn conflict_copy_keeps_owner_responsibility() {
    let mut task = requested_card();
    task.merge_queue_state = None;
    task.pr_mergeable_state = Some("conflicting".into());
    let status = rendered_copy(&task, "Merge: conflict needs attention", "Waiting on you.");
    assert!(status.detail.contains("Request merge so Boss can resolve the conflict"));
    assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
}

#[test]
fn failed_copy_keeps_owner_responsibility() {
    let mut task = requested_card();
    task.ci_required_state = Some("fail".into());
    let status = rendered_copy(&task, "Merge: checks failed", "Waiting on you.");
    assert!(status.detail.contains("inspect the failures"));
    assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST));
}

#[test]
fn automatic_conflict_repair_assigns_responsibility_once() {
    let mut task = requested_card();
    task.merge_queue_state = Some("resolving_conflicts".into());
    let status = rendered_copy(
        &task,
        "Merge: resolving conflicts",
        "Waiting on Boss. Nothing is needed from you.",
    );
    assert_eq!(status.detail, "Boss is fixing the merge conflict.");
    task.merge_revision_work = Some("retry repair".into());
    let status = rendered_copy(
        &task,
        "Merge: resolving conflicts",
        "Waiting on Boss. Nothing is needed from you.",
    );
    assert_eq!(status.detail, "Boss is fixing the merge conflict (retry repair).");
}

#[test]
fn automatic_check_repair_assigns_responsibility_once() {
    let mut task = requested_card();
    task.ci_required_state = Some("fail".into());
    task.merge_queue_detail = Some(r#"{"source":"ci_repair"}"#.into());
    rendered_copy(
        &task,
        "Merge: repairing checks",
        "Waiting on Boss. Nothing is needed from you.",
    );
    task.ci_required_state = None;
    task.merge_queue_detail = Some(r#"{"source":"ci_repair","paused_label":"Repairing checks"}"#.into());
    rendered_copy(
        &task,
        "Merge: repairing checks",
        "Waiting on Boss. Nothing is needed from you.",
    );
}

#[test]
fn automatic_check_retry_assigns_responsibility_once() {
    let mut task = requested_card();
    task.ci_required_state = Some("fail".into());
    task.ci_failure_classifications.push(
        boss_protocol::CiFailureClassification::builder()
            .id("retry")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .head_sha("head")
            .check_name("Build")
            .job_id("job")
            .verdict("infra")
            .decision("retried")
            .created_at("1")
            .build(),
    );
    rendered_copy(
        &task,
        "Merge: retrying checks",
        "Waiting on Boss. Nothing is needed from you.",
    );
}

#[test]
fn boss_progress_assigns_responsibility_once() {
    let mut task = requested_card();
    task.merge_blocking_state = Some(Box::new(
        boss_protocol::MergeBlockingState::builder()
            .kind("merge_blocked")
            .badge_label("Waiting")
            .status_line("Waiting")
            .tooltip("Waiting")
            .next_actor("boss")
            .build(),
    ));
    rendered_copy(
        &task,
        "Merge: waiting for Boss",
        "Waiting on Boss. Nothing is needed from you.",
    );
}

#[test]
fn held_and_continued_requests_assign_responsibility_once() {
    let mut task = requested_card();
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .status("active")
            .requested_at("1")
            .reason(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
            .build(),
    );
    rendered_copy(
        &task,
        "Merge: held for review fix",
        "Waiting on Boss. Nothing is needed from you.",
    );
    let continued = format!("{MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX}Only the retry test changed.");
    task.merge_intent.as_mut().unwrap().reason = None;
    task.merge_intent.as_mut().unwrap().detail = Some(continued.clone());
    let status = rendered_copy(
        &task,
        "Merge: continued",
        "Waiting on Boss. Nothing is needed from you.",
    );
    assert!(status.detail.contains(&continued));
    task.merge_queue_state = Some("queued".into());
    let status = rendered_copy(
        &task,
        "Merge: in queue",
        "Waiting on the merge queue. Nothing is needed from you.",
    );
    assert!(status.detail.contains(&continued));
}

#[test]
fn required_approval_copy_keeps_owner_responsibility() {
    let mut task = requested_card();
    task.review_required_state = Some("required".into());
    let status = rendered_copy(&task, "Merge: approval required", "Waiting on you.");
    assert!(status.detail.contains("needs an approving review"));
    assert!(status.detail.contains("will continue once approved"));
}

#[test]
fn repair_review_copy_keeps_owner_responsibility() {
    let mut task = requested_card();
    task.merge_queue_state = None;
    task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(task.pr_url.as_deref().unwrap())
            .status("needs_review")
            .requested_at("1")
            .detail("Review before merging: The automatic repair changed retry behavior.")
            .build(),
    );
    let status = rendered_copy(&task, "Merge: review needed", "Waiting on you.");
    assert!(
        status
            .detail
            .contains("Review these changes, then request the merge again")
    );
    assert_eq!(status.action.as_deref(), Some(MERGE_POPOVER_ACTION_REQUEST_MERGE));
}

#[test]
fn held_review_fix_when_decision_cannot_run_explains_why_and_assigns_owner_responsibility() {
    let mut question_task = requested_card();
    question_task.merge_intent = Some(
        boss_protocol::MergeIntent::builder()
            .id("request")
            .work_item_id("card")
            .pr_url(question_task.pr_url.as_deref().unwrap())
            .status("active")
            .requested_at("1")
            .reason(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
            .build(),
    );
    question_task.operator_question = Some(
        boss_protocol::OperatorQuestionView::builder()
            .id("q_1")
            .text("Keep the new fallback?")
            .answer_type(boss_protocol::OperatorAnswerType::YesNo)
            .explanation("Need a decision.")
            .asked_at("1")
            .execution_id("exec_1")
            .build(),
    );
    let signals = crate::merge_blocking::MergeBlockingSignals {
        engine_owns_conflicts: true,
        ..Default::default()
    };
    question_task.merge_blocking_state = crate::merge_blocking::resolve(&question_task, Some(&signals)).map(Box::new);
    let q_status = rendered_copy(&question_task, "Merge: needs attention", "Waiting on you.");
    assert!(q_status.detail.contains("An open question on this card"));
    assert!(q_status.detail.contains("Answer the question on the card"));
    assert_eq!(q_status.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST));
    question_task.merge_blocking_state = crate::merge_blocking::resolve(
        &question_task,
        Some(&crate::merge_blocking::MergeBlockingSignals::default()),
    )
    .map(Box::new);
    rendered_copy(&question_task, "Merge: needs attention", "Waiting on you.");

    let mut blocked_task = requested_card();
    blocked_task.status = TaskStatus::Blocked;
    blocked_task.blocked_reason = Some("dependency_failed".into());
    blocked_task.merge_intent = question_task.merge_intent.clone();
    blocked_task.merge_blocking_state = crate::merge_blocking::resolve(&blocked_task, Some(&signals)).map(Box::new);
    let b_status = rendered_copy(&blocked_task, "Merge: needs attention", "Waiting on you.");
    assert!(b_status.detail.contains("This card is blocked"));
    assert!(b_status.detail.contains("Resolve the issue on the card"));
    assert_eq!(b_status.action.as_deref(), Some(MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST));
}

#[test]
fn review_fix_capture_payloads_use_the_resolved_status() {
    for state in ["held", "question", "blocked", "repair"] {
        let mut task = requested_card();
        task.merge_queue_state = None;
        task.merge_intent = Some(
            boss_protocol::MergeIntent::builder()
                .id("capture-request")
                .work_item_id(&task.id)
                .pr_url(task.pr_url.as_deref().unwrap())
                .status("active")
                .requested_at("1")
                .reason(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
                .build(),
        );
        let mut signals = crate::merge_blocking::MergeBlockingSignals {
            engine_owns_conflicts: true,
            ..Default::default()
        };
        if state == "question" {
            task.operator_question = Some(
                boss_protocol::OperatorQuestionView::builder()
                    .id("capture-question")
                    .text("Keep the new fallback?")
                    .answer_type(boss_protocol::OperatorAnswerType::YesNo)
                    .explanation("A decision is needed.")
                    .asked_at("1")
                    .execution_id("capture-execution")
                    .build(),
            );
        }
        if state == "blocked" || state == "repair" {
            task.status = TaskStatus::Blocked;
            task.blocked_reason = Some(
                if state == "repair" {
                    "ci_failure"
                } else {
                    "dependency_failed"
                }
                .into(),
            );
        }
        if state == "repair" {
            signals.has_live_ci_repair = true;
            task.ci_required_state = Some("fail".into());
        }
        task.merge_blocking_state = crate::merge_blocking::resolve(&task, Some(&signals)).map(Box::new);
        let status = resolve(&task, None);
        assert!(!status.summary.is_empty());
        task.merge_popover_status = Some(status);
        println!("MERGE_CAPTURE:{state}:{}", serde_json::to_string(&task).unwrap());
    }
}
