use super::*;

const CREATED: &str = "1790000000";
const OCCURRED: &str = "1790000100";

fn snapshot() -> WorkItemHistorySnapshot {
    WorkItemHistorySnapshot::builder()
        .requested_work_item_id("root")
        .root(
            HistoryTaskRecord::builder()
                .id("root")
                .name("Timeline")
                .kind("task")
                .status("active")
                .created_at(CREATED)
                .updated_at("1790000200")
                .created_via("cli")
                .build(),
        )
        .build()
}

// Exhaustive matching makes adding an event kind require a producing scenario.
// ALL is generated with the enum, not a second hand-maintained inventory.
fn scenario(kind: WorkItemHistoryEventKind) -> WorkItemHistorySnapshot {
    use WorkItemHistoryEventKind::*;
    let mut s = snapshot();
    let audit = |property: &str, old: &str, new: &str| {
        HistoryAuditRow::builder()
            .id(1)
            .work_item_id("root")
            .property(property)
            .old_value(old)
            .new_value(new)
            .actor("engine")
            .changed_at(OCCURRED)
            .basis("observation")
            .build()
    };
    match kind {
        WorkItemCreated => {}
        RevisionCreated | RevisionDelivered => {
            let mut rev = s.root.clone();
            rev.id = "revision".into();
            rev.kind = "revision".into();
            rev.parent_task_id = Some("root".into());
            // Delivery can precede review release and completion.
            rev.revision_delivered_at = Some(OCCURRED.into());
            s.revisions.push(rev);
        }
        RunStarted | RunFinished => s.runs.push(
            HistoryRunRecord::builder()
                .id("run")
                .execution_id("execution")
                .work_item_id("root")
                .execution_kind("task_implementation")
                .status("completed")
                .created_at(CREATED)
                .started_at(CREATED)
                .finished_at(OCCURRED)
                .build(),
        ),
        PrOpened => s
            .audit_rows
            .push(audit("pr_url", "", "https://github.com/spinyfin/mono/pull/1")),
        PrDrafted => s
            .audit_rows
            .push(audit("pr_draft_created", "", "https://github.com/spinyfin/mono/pull/1")),
        PrPublished => s.audit_rows.push(audit(
            "pr_draft_published",
            "",
            "https://github.com/spinyfin/mono/pull/1",
        )),
        PrReturnedToDraft => s.audit_rows.push(audit(
            "pr_draft_returned",
            "",
            "https://github.com/spinyfin/mono/pull/1",
        )),
        ParkScheduleChanged => s.audit_rows.push(audit("park_schedule", "", r#"{"event":"woken"}"#)),
        PrHeadUpdated => s.audit_rows.push(audit("pr_head_sha", "before", "after")),
        CiResult => s.audit_rows.push(audit("ci_required_state", "pending", "passed")),
        ExecutionAbandoned => s.audit_rows.push(audit("execution_abandoned", "running", "abandoned")),
        MergeRequested | MergeQueued | MergeNote | MergeCancelled | MergeDequeued | MergeDeferred | MergeEnded
        | PrMerged => {
            let event = match kind {
                MergeRequested => "accepted",
                MergeQueued => "enqueued",
                MergeNote => "an_unknown_name",
                MergeCancelled => "cleared",
                MergeDequeued => "dequeued",
                MergeDeferred => "confirmation_required",
                MergeEnded => "attempt_failed",
                PrMerged => "merged",
                _ => unreachable!(),
            };
            s.audit_rows
                .push(audit("merge_intent", "", &json!({"event": event}).to_string()));
        }
        WorkItemArchived => s.audit_rows.push(audit("status", "done", "archived")),
        WorkItemRestored => s.audit_rows.push(audit("status", "archived", "done")),
        ReviewGuideViewed => s
            .audit_rows
            .push(audit("review_guide_viewed", "", r#"{"version_id":"version"}"#)),
        ReviewCompleted => s.review_verdicts.push(
            HistoryReviewVerdictRecord::builder()
                .id("verdict")
                .execution_id("review")
                .work_item_id("root")
                .gate_outcome("approved")
                .created_at(OCCURRED)
                .build(),
        ),
        ReviewGuideGenerated => s.guide_versions.push(
            HistoryGuideVersionRecord::builder()
                .id("version")
                .series_id("series")
                .comparison_id("comparison")
                .attempt_id("attempt")
                .pr_url("https://github.com/spinyfin/mono/pull/1")
                .prompt_version("v1")
                .generated_at(OCCURRED)
                .build(),
        ),
        ReviewGuideFailed => s.guide_failed_attempts.push(
            HistoryGuideFailedAttemptRecord::builder()
                .id("attempt")
                .series_id("series")
                .comparison_id("comparison")
                .pr_url("https://github.com/spinyfin/mono/pull/1")
                .status("failed")
                .created_at(CREATED)
                .finished_at(OCCURRED)
                .build(),
        ),
        AttentionRaised | AttentionResolved | DecisionRecorded => s.operator_questions.push(
            HistoryOperatorQuestionRecord::builder()
                .id("question")
                .work_item_id("root")
                .status(if kind == AttentionResolved {
                    "withdrawn"
                } else {
                    "answered"
                })
                .question_json(r#"{"question":"Proceed?"}"#)
                .created_at(CREATED)
                .answered_at(OCCURRED)
                .withdrawn_at(OCCURRED)
                .build(),
        ),
        // Activity-only classifications: the per-item timeline has no
        // separate row for these, so there is no scenario to build.
        _ => {}
    }
    s
}

#[test]
fn every_event_kind_produced_from_current_records_has_an_occurrence_time() {
    for &kind in WorkItemHistoryEventKind::ALL {
        if matches!(
            kind,
            WorkItemHistoryEventKind::ReviewStarted
                | WorkItemHistoryEventKind::WorkItemDeleted
                | WorkItemHistoryEventKind::WorkItemFailed
                | WorkItemHistoryEventKind::WorkItemResumed
                | WorkItemHistoryEventKind::WorkItemStarted
        ) {
            continue;
        }
        let history = build_work_item_history(&scenario(kind), false, 1_800_000_000);
        assert!(
            history.events.iter().any(|e| e.kind == kind),
            "scenario must produce {kind:?}"
        );
        for event in history.events {
            assert!(
                event.occurred_at_epoch_s.is_some(),
                "{} ({:?}) lacks time",
                event.id,
                event.kind
            );
            assert!(
                event.occurred_at_rfc3339.is_some(),
                "{} lacks normalized time",
                event.id
            );
        }
    }
}

#[test]
fn delivery_and_withdrawal_use_their_own_times_and_legacy_failures_stay_unknown() {
    let mut s = scenario(WorkItemHistoryEventKind::RevisionDelivered);
    s.revisions[0].completed_at = Some("1790000900".into());
    let delivery = build_work_item_history(&s, false, 1_800_000_000)
        .events
        .into_iter()
        .find(|e| e.kind == WorkItemHistoryEventKind::RevisionDelivered)
        .unwrap();
    assert_eq!(delivery.occurred_at_epoch_s, Some(1_790_000_100));

    for kind in [
        WorkItemHistoryEventKind::AttentionResolved,
        WorkItemHistoryEventKind::ReviewGuideFailed,
    ] {
        let mut s = scenario(kind);
        if let Some(question) = s.operator_questions.first_mut() {
            question.withdrawn_at = None; // An earlier answer is not the withdrawal.
        }
        if let Some(attempt) = s.guide_failed_attempts.first_mut() {
            attempt.finished_at = None; // Creation is not failure.
        }
        let event = build_work_item_history(&s, false, 1_800_000_000)
            .events
            .into_iter()
            .find(|e| e.kind == kind)
            .unwrap();
        assert_eq!(event.occurred_at_epoch_s, None);
        assert_eq!(event.occurred_at_rfc3339, None);
    }
}

#[test]
fn synthesized_heads_and_each_attention_source_use_their_occurrence_time() {
    let mut s = snapshot();
    s.executions.push(
        HistoryExecutionRecord::builder()
            .id("execution")
            .work_item_id("root")
            .kind("task_implementation")
            .status("running")
            .created_at(CREATED)
            .pr_head_before("before")
            .pr_head_after("after")
            .pr_head_recorded_at(OCCURRED)
            .build(),
    );
    s.attention_items.push(
        HistoryAttentionItemRecord::builder()
            .id("item")
            .work_item_id("root")
            .kind("test")
            .status("resolved")
            .title("Attention")
            .created_at(CREATED)
            .resolved_at(OCCURRED)
            .build(),
    );
    s.attention_groups.push(
        HistoryAttentionGroupRecord::builder()
            .id("group")
            .work_item_id("root")
            .kind("test")
            .state("dismissed")
            .created_at(CREATED)
            .actioned_at(CREATED)
            .dismissed_at(OCCURRED)
            .build(),
    );
    s.decisions.push(
        HistoryDecisionRecord::builder()
            .id("decision")
            .work_item_id("root")
            .source("review_scope_decision")
            .kind("scope")
            .status("in_scope")
            .title("Scope")
            .created_at(CREATED)
            .answered_at(OCCURRED)
            .build(),
    );
    let history = build_work_item_history(&s, false, 1_800_000_000);
    for event in history.events {
        let expected = match event.kind {
            WorkItemHistoryEventKind::WorkItemCreated | WorkItemHistoryEventKind::AttentionRaised => 1_790_000_000,
            _ => 1_790_000_100,
        };
        assert_eq!(event.occurred_at_epoch_s, Some(expected), "{}", event.id);
    }
    s.executions[0].pr_head_recorded_at = None;
    s.executions[0].finished_at = Some("1790000900".into());
    let head = build_work_item_history(&s, false, 1_800_000_000)
        .events
        .into_iter()
        .find(|e| e.kind == WorkItemHistoryEventKind::PrHeadUpdated)
        .unwrap();
    assert_eq!(
        head.occurred_at_epoch_s, None,
        "finishing a run is not observing a PR head"
    );
}

#[test]
fn routed_followup_decision_uses_its_title() {
    let mut s = snapshot();
    s.decisions.push(
        HistoryDecisionRecord::builder()
            .id("gk")
            .work_item_id("root")
            .source("gatekeeper_routed_followup")
            .kind("create_followup")
            .status("filed")
            .title("Filed a follow-up in product `nativelink` because it owns repository `spinyfin/nativelink`")
            .actor("bg_coordinator")
            .detail("Created task_new from this item.")
            .created_at(OCCURRED)
            .build(),
    );
    let event = build_work_item_history(&s, false, 1_800_000_000)
        .events
        .into_iter()
        .find(|e| e.id == "decision:gk")
        .unwrap();
    assert_eq!(event.kind, WorkItemHistoryEventKind::DecisionRecorded);
    assert_eq!(
        event.title,
        "Filed a follow-up in product `nativelink` because it owns repository `spinyfin/nativelink`"
    );
    assert_eq!(event.actor.as_deref(), Some("bg_coordinator"));
}

#[test]
fn archive_only_emits_delivery_when_it_was_recorded_before_archival() {
    let mut s = scenario(WorkItemHistoryEventKind::RevisionDelivered);
    s.revisions[0].status = "archived".into();
    s.revisions[0].completed_at = Some("1790000900".into());
    let history = build_work_item_history(&s, false, 1_800_000_000);
    let delivery = history
        .events
        .iter()
        .find(|e| e.kind == WorkItemHistoryEventKind::RevisionDelivered)
        .unwrap();
    assert_eq!(delivery.occurred_at_epoch_s, Some(1_790_000_100));

    s.revisions[0].revision_delivered_at = None;
    let history = build_work_item_history(&s, false, 1_800_000_000);
    assert!(
        !history
            .events
            .iter()
            .any(|e| e.kind == WorkItemHistoryEventKind::RevisionDelivered)
    );
}

#[test]
fn legacy_delivery_stays_unknown_after_review_settles_at_parent_merge() {
    let mut s = scenario(WorkItemHistoryEventKind::RevisionDelivered);
    s.revisions[0].revision_delivered_at = None;
    for status in ["in_review", "done"] {
        s.revisions[0].status = status.into();
        if status == "done" {
            s.revisions[0].completed_at = Some("1790000900".into());
        }
        let history = build_work_item_history(&s, false, 1_800_000_000);
        let delivery = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::RevisionDelivered)
            .unwrap();
        assert_eq!(delivery.occurred_at_epoch_s, None);
        assert_eq!(delivery.occurred_at_rfc3339, None);
    }
}
