//! Ordering, retirement, and wired-effect tests for over-limit auto-split vs
//! background-coordinator gatekeeper triage.

use super::*;
use boss_protocol::{
    AnswerOptionLabels, CreateExecutionInput, ExecutionKind, ExecutionStatus, FileCountBypassSpec, FrontendEvent,
    FrontendRequest, GatekeeperDisposition, GatekeeperEventState, OperatorAnswerType, OperatorQuestion,
    OperatorQuestionStatus, ProposalKind, RunDoneOutcome, RunDoneProposalPayload, TaskStatus, WorkItem,
};
use boss_work_db::{
    OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE, OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON, ProposalApplyFlags,
    SubmitWorkerProposalInput,
};

const INCIDENT_QUESTION_TEXT: &str =
    "Build the 'act on non-blocking review findings' buttons as one large pull request?";

const INCIDENT_EXPLANATION: &str = "\
Context:
Implementing the non-blocking review findings actions touches roughly 36 files across engine routing and UI buttons, above the 30-file limit.
Yes:
Keep the work in one large pull request and grant a size exception for this change.
No:
The work is restructured into a small project of three pieces so each pull request stays under the file limit.
Recommendation:
Choose No so the work lands in smaller reviewable pieces.";

fn create_chore_with_repo(state: &ServerState, product_id: &str, name: &str) -> Task {
    create_test_chore_manual(&state.work_db, product_id.to_owned(), name)
}

fn over_limit_split_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Split this 36-file change (limit 30) by landing 'Add engine routing for non-blocking review findings' first.".into(),
        answer_type: OperatorAnswerType::CreatePrerequisiteTask {
            name: "Add engine routing for non-blocking review findings".into(),
            brief: "Add engine RPC and storage routing for non-blocking review finding actions.".into(),
            file_count_bypass: Some(FileCountBypassSpec::new(36, 30)),
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: "Context:\n projected footprint is 36 files against the 30-file limit.\nRecommendation:\nLand the engine routing prerequisite first.".into(),
    }
}

fn submit_over_limit_split_done(state: &ServerState, execution_id: &str, work_item_id: &str) -> OperatorQuestion {
    let split_q = over_limit_split_question();
    let payload = serde_json::to_string(&RunDoneProposalPayload {
        outcome: RunDoneOutcome::Blocked,
        summary: "Over 30-file limit at 36 files; splitting engine routing prerequisite first".into(),
        question: Some(split_q.clone()),
        queue_ci_evidence: None,
        superseded_by: None,
    })
    .unwrap();
    state
        .work_db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id,
                work_item_id,
                kind: ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: &format!("over-limit-split-{execution_id}"),
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    state
        .work_db
        .record_worker_awaiting_operator_answer(execution_id, "Over-limit change split", &split_q)
        .unwrap();
    split_q
}

fn start_running_chore_execution(
    state: &ServerState,
    dir: &tempfile::TempDir,
    work_item_id: &str,
    idx: usize,
) -> String {
    let exec = state
        .work_db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    state
        .work_db
        .start_execution_run(
            &exec.id,
            &format!("worker-{idx}"),
            "mono",
            &format!("lease-{idx}"),
            &format!("workspace-{idx}"),
            dir.path().to_str().unwrap(),
        )
        .unwrap();
    exec.id
}

fn resolve_for_event(event_id: &str, value: Value) -> Value {
    json!({
        "type": "resolve_gatekeeper_event",
        "event_id": event_id,
        "outcome": placeholder_outcome("Deferred over-limit size handling to the engine auto-split path"),
        "resolution": value
    })
}

#[tokio::test]
async fn over_limit_escalation_triage_before_auto_split_defers_and_never_raises_owner_question() {
    let (state, dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    let product = create_test_product(&state.work_db);
    let chore = create_chore_with_repo(&state, &product.id, "Add act-on-non-blocking-review-findings buttons");
    let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

    // Run 1 escalates effort for ~36 files (over the 30-file limit).
    let esc_payload = json!({
        "requested_level": "large",
        "reason": "Change touches ~36 files (over the 30-file limit) across engine routing and app buttons"
    })
    .to_string();
    state
        .work_db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &run1_id,
                work_item_id: &chore.id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &esc_payload,
                idempotency_key: "run1-over-limit-escalation",
            },
            ProposalApplyFlags {
                auto_apply_effort_escalation: true,
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let release = state
        .work_db
        .release_execution_for_effort_escalation(&run1_id, "auto-applied effort escalation")
        .unwrap()
        .expect("run 1 released");
    let run2 = release.successor_execution.expect("run 2 queued at escalated effort");
    state
        .work_db
        .start_execution_run(
            &run2.id,
            "worker-2",
            "mono",
            "lease-2",
            "workspace-2",
            dir.path().to_str().unwrap(),
        )
        .unwrap();

    // Background coordinator claims Run 1's effort_escalation event while Run 2 is running.
    let queued = state
        .work_db
        .get_active_gatekeeper_event_for_item(&chore.id)
        .unwrap()
        .expect("queued effort_escalation event");
    let evaluating = state
        .work_db
        .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
        .unwrap()
        .expect("evaluating effort_escalation event");
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: evaluating.id.clone(),
        spawn_token: "spawn-secret".into(),
    }));

    // 1. Attempting to raise the 'one large PR vs split into 3-piece project' card fails loudly.
    let rejected_split_card = request(
        &state,
        resolve_for_event(
            &evaluating.id,
            json!({
                "outcome": "raise_card",
                "on_item": chore.id,
                "question": {
                    "text": INCIDENT_QUESTION_TEXT,
                    "answer_type": {"kind": "yes_no"},
                    "explanation": INCIDENT_EXPLANATION
                }
            }),
        ),
    )
    .await;
    assert_eq!(
        rejected_split_card["type"], "gatekeeper_rejected",
        "{rejected_split_card}"
    );
    assert_eq!(
        rejected_split_card["reason"], "invalid_resolution",
        "{rejected_split_card}"
    );

    // 2. Attempting to raise even a wired card while Run 2 is unfinished also fails loudly.
    let rejected_live_run_card = request(
        &state,
        resolve_for_event(
            &evaluating.id,
            json!({
                "outcome": "raise_card",
                "on_item": chore.id,
                "question": {
                    "text": "Replace the build credential?",
                    "answer_type": {"kind": "yes_no"},
                    "explanation": EXPLANATION
                }
            }),
        ),
    )
    .await;
    assert_eq!(
        rejected_live_run_card["type"], "gatekeeper_rejected",
        "{rejected_live_run_card}"
    );
    assert_eq!(
        rejected_live_run_card["reason"], "invalid_resolution",
        "{rejected_live_run_card}"
    );
    assert!(
        rejected_live_run_card["message"]
            .as_str()
            .unwrap_or_default()
            .contains("running or queued execution"),
        "{rejected_live_run_card}"
    );
    assert!(state.work_db.list_operator_questions(&chore.id).unwrap().is_empty());

    // 3. Deferring the auto-applied effort escalation with `--outcome answer` (no `--answer`) succeeds cleanly.
    let deferred = request(&state, resolve_for_event(&evaluating.id, json!({"outcome": "answer"}))).await;
    assert_eq!(deferred["type"], "gatekeeper_event", "{deferred}");
    assert_eq!(deferred["detail"]["event"]["disposition"], "answered", "{deferred}");
    state.bind_gatekeeper_event(None);

    // 4. Run 2 finishes by declaring the over-limit split -> auto-split creates and schedules
    //    the prerequisite chore, links `blocks`, and leaves zero owner questions.
    submit_over_limit_split_done(&state, &run2.id, &chore.id);

    assert!(
        state.work_db.list_operator_questions(&chore.id).unwrap().is_empty(),
        "no owner question card may exist after over-limit escalation + auto-split"
    );
    assert_eq!(
        state
            .work_db
            .gatekeeper_digest_filtered(Some(&product.id), Some(&chore.id), 20)
            .unwrap()
            .owner_pending_count,
        0
    );
    let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(updated.status, TaskStatus::Blocked);
    assert_eq!(updated.blocked_reason.as_deref(), Some("dependency"));
    assert!(updated.operator_question.is_none());
    assert!(
        updated.description.contains("## Over-limit change split automatically"),
        "{}",
        updated.description
    );
    let prereq_ids = state.work_db.gating_prereqs_for(&chore.id).unwrap();
    assert_eq!(prereq_ids.len(), 1);
    let WorkItem::Chore(prereq) = state.work_db.get_work_item(&prereq_ids[0]).unwrap() else {
        panic!("expected prerequisite chore");
    };
    assert_eq!(prereq.name, "Add engine routing for non-blocking review findings");
    assert!(prereq.autostart, "auto-split prerequisite must be scheduled");
}

#[tokio::test]
async fn over_limit_auto_split_before_or_during_escalation_triage_retires_triage_event() {
    for already_evaluating in [true, false] {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Add act-on-non-blocking-review-findings buttons");
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Projected ~36 files over 30-file limit"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run1_id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: "run1-race-escalation",
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: true,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        let release = state
            .work_db
            .release_execution_for_effort_escalation(&run1_id, "auto-applied effort escalation")
            .unwrap()
            .expect("run 1 released");
        let run2 = release.successor_execution.expect("run 2 queued");
        state
            .work_db
            .start_execution_run(
                &run2.id,
                "worker-2",
                "mono",
                "lease-2",
                "workspace-2",
                dir.path().to_str().unwrap(),
            )
            .unwrap();

        let event = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("active effort_escalation event");
        if already_evaluating {
            state
                .work_db
                .mark_gatekeeper_event_evaluating(&event.id, Some("spawn-secret"))
                .unwrap()
                .expect("marked evaluating");
            state.bind_gatekeeper_event(Some(GatekeeperBinding {
                event_id: event.id.clone(),
                spawn_token: "spawn-secret".into(),
            }));
        }

        // Run 2 triggers the engine's automatic over-limit split BEFORE triage resolves!
        submit_over_limit_split_done(&state, &run2.id, &chore.id);

        let retired_event = state
            .work_db
            .get_gatekeeper_event(&event.id)
            .unwrap()
            .expect("gatekeeper event exists");
        assert_eq!(retired_event.state, GatekeeperEventState::Resolved);
        assert_eq!(
            retired_event.disposition,
            Some(GatekeeperDisposition::QuestionWithdrawn)
        );
        assert_eq!(
            retired_event.decision_summary.as_deref(),
            Some(OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE)
        );
        assert_eq!(
            state
                .work_db
                .gatekeeper_digest_filtered(Some(&product.id), Some(&chore.id), 20)
                .unwrap()
                .owner_pending_count,
            0
        );

        if already_evaluating {
            // An in-flight coordinator turn attempting to finish or raise a card after auto-split
            // is refused with the retirement note and cannot overwrite `blocked: dependency`.
            let stale_reply = request(&state, resolve_for_event(&event.id, json!({"outcome": "answer"}))).await;
            assert_eq!(stale_reply["type"], "gatekeeper_rejected", "{stale_reply}");
            assert_eq!(stale_reply["reason"], "event_required", "{stale_reply}");
            assert!(
                stale_reply["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE),
                "{stale_reply}"
            );
        } else {
            // Defense-in-depth: even if a queued effort_escalation row were present on an
            // already-split item, `mark_gatekeeper_event_evaluating` retires it instead of starting a turn.
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE gatekeeper_events SET state = 'queued', disposition = NULL, resolved_at = NULL, decision_summary = NULL WHERE id = ?1",
                    [&event.id],
                )
                .unwrap();
            assert!(
                state
                    .work_db
                    .mark_gatekeeper_event_evaluating(&event.id, Some("spawn-secret"))
                    .unwrap()
                    .is_none(),
                "dispatcher pickup must retire a queued effort_escalation on an already-split item"
            );
            let after_pickup = state.work_db.get_gatekeeper_event(&event.id).unwrap().unwrap();
            assert_eq!(after_pickup.state, GatekeeperEventState::Resolved);
            assert_eq!(after_pickup.disposition, Some(GatekeeperDisposition::QuestionWithdrawn));
        }

        assert!(state.work_db.list_operator_questions(&chore.id).unwrap().is_empty());
        let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(updated.status, TaskStatus::Blocked);
        assert_eq!(updated.blocked_reason.as_deref(), Some("dependency"));
    }
}

#[tokio::test]
async fn pre_existing_open_and_pending_questions_are_retired_with_a_note_when_auto_split_runs() {
    for question_status in ["open", "pending_gatekeeper"] {
        let (state, dir) = test_server_state();
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Add act-on-non-blocking-review-findings buttons");
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

        // Seed a pre-existing question card (either already open on the board or pending_gatekeeper)
        // along with its gatekeeper event on the chore before Run 2 performs the over-limit split.
        let seeded_question_id = format!("oq_preexisting_{question_status}");
        let seeded_gk_id = format!("gk_preexisting_{question_status}");
        let card_json = serde_json::to_string(&OperatorQuestion {
            text: INCIDENT_QUESTION_TEXT.into(),
            answer_type: OperatorAnswerType::YesNo,
            explanation: INCIDENT_EXPLANATION.into(),
        })
        .unwrap();
        {
            let conn = state.work_db.connect().unwrap();
            let (gk_state, gk_disp, gk_summary, gk_result_q, task_blocked_reason) = if question_status == "open" {
                (
                    "resolved",
                    Some("raised_card"),
                    Some("Raised size decision card"),
                    Some(seeded_question_id.as_str()),
                    "awaiting_operator_answer",
                )
            } else {
                ("evaluating", None, None, None, "awaiting_gatekeeper")
            };
            conn.execute(
                "INSERT INTO gatekeeper_events
                 (id, work_item_id, product_id, execution_id, trigger_kind, operator_question_id,
                  original_payload_json, task_snapshot_updated_at, task_description_sha256,
                  state, disposition, decision_summary, result_question_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'operator_question', ?5, '{}', '1', 'sha', ?6, ?7, ?8, ?9, '1')",
                params![
                    seeded_gk_id,
                    chore.id,
                    chore.product_id,
                    run1_id,
                    (question_status == "pending_gatekeeper").then_some(seeded_question_id.as_str()),
                    gk_state,
                    gk_disp,
                    gk_summary,
                    gk_result_q,
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO operator_questions
                 (id, work_item_id, execution_id, question_json, status, created_at, gatekeeper_event_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, '1', ?6)",
                params![
                    seeded_question_id,
                    chore.id,
                    run1_id,
                    card_json,
                    question_status,
                    seeded_gk_id,
                ],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = ?2, blocked_detail = ?3 WHERE id = ?1",
                params![chore.id, task_blocked_reason, INCIDENT_QUESTION_TEXT],
            )
            .unwrap();
        }

        // Now Run 2 performs the over-limit split.
        let run2_id = start_running_chore_execution(&state, &dir, &chore.id, 2);
        submit_over_limit_split_done(&state, &run2_id, &chore.id);

        let questions = state.work_db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
        assert_eq!(
            questions[0].withdrawn_reason.as_deref(),
            Some(OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON)
        );

        let gk = state
            .work_db
            .get_gatekeeper_event(&seeded_gk_id)
            .unwrap()
            .expect("seeded gatekeeper event");
        assert_eq!(gk.state, GatekeeperEventState::Resolved);
        assert!(
            gk.decision_summary
                .as_deref()
                .unwrap_or_default()
                .contains(OVER_LIMIT_AUTO_SPLIT_RETIREMENT_NOTE),
            "gatekeeper event must record automatic retirement note: {:?}",
            gk.decision_summary
        );
        assert_eq!(
            state
                .work_db
                .gatekeeper_digest_filtered(Some(&product.id), Some(&chore.id), 20)
                .unwrap()
                .owner_pending_count,
            0
        );

        let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(updated.status, TaskStatus::Blocked);
        assert_eq!(updated.blocked_reason.as_deref(), Some("dependency"));
        assert!(updated.operator_question.is_none());
        assert!(
            updated.description.contains("## Over-limit change split automatically"),
            "{}",
            updated.description
        );
        let expected_note = format!(
            "- **Retired earlier question:** `{seeded_question_id}` — retired automatically because this over-limit change was split into a prerequisite pull request."
        );
        assert!(
            updated.description.contains(&expected_note),
            "expected retired-question note in description:\n{}",
            updated.description
        );
    }
}

#[tokio::test]
async fn unwired_answer_effects_fail_loudly_in_triage_and_kill_switch_toggles_live() {
    let (state, _dir, item) = fixture();
    question(&state, &item, json!({"kind": "yes_no"}));

    let unwired_cases = [
        (
            INCIDENT_QUESTION_TEXT,
            INCIDENT_EXPLANATION,
            "over-limit single PR vs 3-piece project split",
        ),
        (
            "Close this item because the migration already shipped?",
            "Context:\nThe migration landed yesterday.\nYes:\nClose this item without starting another worker.\nNo:\nResume a worker to verify.\nRecommendation:\nChoose Yes.",
            "complete without complete_item_on_yes",
        ),
        (
            "Start switching off the old PR-reporting paths now, before the new path's 24-hour production trial has run?",
            "Context:\nThe new PR-reporting path has not finished its 24-hour production trial.\nYes:\nStart switching off the old paths now.\nNo:\nLeaves this work waiting. Nothing else changes.\nRecommendation:\nChoose No.",
            "stay waiting on plain yes/no",
        ),
        (
            "Keep working on the flaky suite?",
            "Context:\nThe suite failed twice.\nYes:\nResume a worker to investigate.\nNo:\nPark this chore in the backlog.\nRecommendation:\nChoose Yes.",
            "park on plain yes/no",
        ),
        (
            "Extract the schema helper first?",
            "Context:\nA helper is missing on main.\nYes:\nCreate a prerequisite task for the helper and wait for it.\nNo:\nContinue in this branch.\nRecommendation:\nChoose Yes.",
            "create prerequisite on plain yes/no",
        ),
    ];

    for (q_text, explanation, label) in unwired_cases {
        let before = snapshot(&state);
        let raise_reply = request(
            &state,
            resolution(json!({
                "outcome": "raise_card",
                "on_item": item.id,
                "question": {
                    "text": q_text,
                    "answer_type": {"kind": "yes_no"},
                    "explanation": explanation
                }
            })),
        )
        .await;
        assert_eq!(
            raise_reply["type"], "gatekeeper_rejected",
            "RaiseCard must reject unwired case ({label}): {raise_reply}"
        );
        assert_eq!(
            raise_reply["reason"], "invalid_resolution",
            "RaiseCard must fail with invalid_resolution ({label}): {raise_reply}"
        );
        assert_eq!(snapshot(&state), before, "RaiseCard rejection must be atomic ({label})");

        let forward_reply = request(
            &state,
            resolution(json!({
                "outcome": "forward",
                "text": q_text,
                "explanation": explanation
            })),
        )
        .await;
        assert_eq!(
            forward_reply["type"], "gatekeeper_rejected",
            "Forward must reject unwired case ({label}): {forward_reply}"
        );
        assert_eq!(
            forward_reply["reason"], "invalid_resolution",
            "Forward must fail with invalid_resolution ({label}): {forward_reply}"
        );
        assert_eq!(snapshot(&state), before, "Forward rejection must be atomic ({label})");
    }

    // Live runtime kill switch (`gatekeeper_over_limit_split_guard`) disables and restores enforcement.
    let sink = make_session_sink();
    let mk_dispatch = |req_id: &str| {
        crate::app::Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("flag-session")
            .request_id(req_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    };

    crate::app::engine_meta::handle_set_feature_flag(
        mk_dispatch("set-off"),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG.into(),
            enabled: false,
            source: Some("bossctl".into()),
        },
    )
    .await;
    let set_off = sink.next().await.expect("flag set event");
    sink.complete_response_delivery(set_off.request_id.as_deref(), true);
    assert!(matches!(
        set_off.payload,
        FrontendEvent::FeatureFlagSet { enabled: false, .. }
    ));
    assert!(!state.work_db.gatekeeper_over_limit_split_guard_enabled().unwrap());

    crate::app::engine_meta::handle_unset_feature_flag(
        mk_dispatch("unset-default-on"),
        FrontendRequest::UnsetFeatureFlag {
            name: boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG.into(),
            source: Some("bossctl".into()),
        },
    )
    .await;
    let unset_on = sink.next().await.expect("flag unset event");
    sink.complete_response_delivery(unset_on.request_id.as_deref(), true);
    assert!(matches!(
        unset_on.payload,
        FrontendEvent::FeatureFlagSet { enabled: true, .. }
    ));
    assert!(state.work_db.gatekeeper_over_limit_split_guard_enabled().unwrap());

    // With the kill switch back to default ON, unwired Forward still fails loudly.
    let after_restore = request(
        &state,
        resolution(json!({
            "outcome": "forward",
            "text": INCIDENT_QUESTION_TEXT,
            "explanation": INCIDENT_EXPLANATION
        })),
    )
    .await;
    assert_eq!(after_restore["type"], "gatekeeper_rejected", "{after_restore}");

    // And toggling OFF allows forwarding when operators explicitly disable the guard.
    crate::app::engine_meta::handle_set_feature_flag(
        mk_dispatch("set-off-again"),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG.into(),
            enabled: false,
            source: Some("bossctl".into()),
        },
    )
    .await;
    let set_off_2 = sink.next().await.expect("flag set event 2");
    sink.complete_response_delivery(set_off_2.request_id.as_deref(), true);
    let legacy_forward = request(
        &state,
        resolution(json!({
            "outcome": "forward",
            "text": INCIDENT_QUESTION_TEXT,
            "explanation": INCIDENT_EXPLANATION
        })),
    )
    .await;
    assert_eq!(legacy_forward["type"], "gatekeeper_event", "{legacy_forward}");
}

#[tokio::test]
async fn escalation_for_size_without_worker_split_enacts_two_way_and_three_way_splits_and_retires_existing_question() {
    // 1. Two-way split enacted by background coordinator on size escalation (with pre-existing open question).
    {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Add act-on-non-blocking-review-findings buttons");
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Projected ~36 files over 30-file limit across engine routing and UI buttons; no split declared yet"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run1_id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: "coord-2way-esc",
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: true,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        let release = state
            .work_db
            .release_execution_for_effort_escalation(&run1_id, "auto-applied effort escalation")
            .unwrap()
            .expect("run 1 released");
        let run2 = release.successor_execution.expect("run 2 queued");
        state
            .work_db
            .start_execution_run(
                &run2.id,
                "worker-2",
                "mono",
                "lease-2",
                "workspace-2",
                dir.path().to_str().unwrap(),
            )
            .unwrap();

        // Seed an already-open split question on the chore before coordinator split runs.
        {
            let conn = state.work_db.connect().unwrap();
            let q_json = serde_json::to_string(&OperatorQuestion {
                text: INCIDENT_QUESTION_TEXT.into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: INCIDENT_EXPLANATION.into(),
            })
            .unwrap();
            conn.execute(
                "INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, status, created_at)
                 VALUES ('oq_open_split_2way', ?1, ?2, ?3, 'open', '1')",
                params![chore.id, run1_id, q_json],
            )
            .unwrap();
        }

        let queued = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("queued effort_escalation event");
        let evaluating = state
            .work_db
            .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
            .unwrap()
            .expect("evaluating effort_escalation event");
        state.bind_gatekeeper_event(Some(GatekeeperBinding {
            event_id: evaluating.id.clone(),
            spawn_token: "spawn-secret".into(),
        }));

        let reply = request(
            &state,
            json!({
                "type": "resolve_gatekeeper_event",
                "event_id": evaluating.id,
                "outcome": {
                    "situation": "Worker escalated effort after estimating ~36 changed files (limit 30) without declaring a split.",
                    "decision": "Split into an engine routing prerequisite and a UI follow-on PR.",
                    "reason": "RPC/storage routing (~18 files) separates cleanly from macOS UI button wiring (~18 files).",
                    "actions": ["Enacted 2-way capability-boundary split."]
                },
                "resolution": {
                    "outcome": "split",
                    "plan": {
                        "projected_file_count": 36,
                        "file_count_limit": 30,
                        "prerequisites": [
                            {
                                "name": "Add engine routing for non-blocking review findings",
                                "description": "Add protocol and engine storage/RPC routing for non-blocking review finding actions.",
                                "effort": "medium"
                            }
                        ],
                        "remaining_description": "Wire macOS app buttons to the landed engine routing RPCs."
                    }
                }
            }),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");

        // Unsplit Run 2 was cancelled and replaced by a waiting_dependency continuation.
        assert_eq!(
            state.work_db.get_execution(&run2.id).unwrap().status,
            ExecutionStatus::Cancelled
        );
        let chore_execs = state.work_db.list_executions(Some(&chore.id)).unwrap();
        assert!(
            chore_execs
                .iter()
                .any(|e| e.status == ExecutionStatus::WaitingDependency),
            "original item must have a waiting_dependency continuation: {chore_execs:?}"
        );

        // Pre-existing open question was retired automatically with a note; no new card was raised.
        let questions = state.work_db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
        assert_eq!(
            questions[0].withdrawn_reason.as_deref(),
            Some(OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON)
        );
        let digest = state
            .work_db
            .gatekeeper_digest_filtered(Some(&product.id), Some(&chore.id), 20)
            .unwrap();
        assert_eq!(digest.owner_pending_count, 0);
        let summary_text = digest.events[0].event.decision_summary.as_deref().unwrap_or_default();
        assert!(
            summary_text.contains("boss-work-item://reveal/"),
            "digest summary must record clickable link to created item: {summary_text}"
        );
        assert!(
            summary_text.contains("Add engine routing for non-blocking review findings"),
            "{summary_text}"
        );

        // Prerequisite 1 is created and has an execution immediately minted/dispatched (never gated or cancelled).
        let prereqs = state.work_db.gating_prereqs_for(&chore.id).unwrap();
        assert_eq!(prereqs.len(), 1);
        let WorkItem::Chore(p1) = state.work_db.get_work_item(&prereqs[0]).unwrap() else {
            panic!("expected prerequisite chore");
        };
        assert_eq!(p1.name, "Add engine routing for non-blocking review findings");
        assert_eq!(p1.effort_level, Some(boss_protocol::EffortLevel::Medium));
        assert!(state.work_db.gating_prereqs_for(&p1.id).unwrap().is_empty());
        let p1_execs = state.work_db.list_executions(Some(&p1.id)).unwrap();
        assert!(
            !p1_execs.is_empty()
                && p1_execs.iter().all(|e| !matches!(
                    e.status,
                    ExecutionStatus::WaitingDependency | ExecutionStatus::Cancelled
                )),
            "first prerequisite must have an execution scheduled for immediate dispatch: {p1_execs:?}"
        );

        let WorkItem::Chore(updated) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(updated.status, TaskStatus::Blocked);
        assert_eq!(updated.blocked_reason.as_deref(), Some("dependency"));
        assert!(updated.operator_question.is_none());
        assert!(
            updated
                .description
                .contains("### Remaining scope for final pull request")
        );
        assert!(updated.description.contains("## Over-limit change split automatically"));
        assert!(
            updated
                .description
                .contains("- **Retired earlier question:** `oq_open_split_2way`"),
            "{}",
            updated.description
        );
    }

    // 2. Three-way split enacted by background coordinator in one atomic action (lifting single-item repair limit).
    {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(
            &state,
            &product.id,
            "Surface work-item provenance across storage, RPC, and UI",
        );
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

        // Worker escalates effort for size (~48 files) WITHOUT auto-release (e.g. live worker still waiting with open attention),
        // plus a pre-existing open split question on the chore.
        {
            let conn = state.work_db.connect().unwrap();
            let q_json = serde_json::to_string(&OperatorQuestion {
                text: "Build work-item provenance as one large pull request?".into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: INCIDENT_EXPLANATION.into(),
            })
            .unwrap();
            conn.execute(
                "INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, status, created_at)
                 VALUES ('oq_open_split_3way', ?1, ?2, ?3, 'open', '1')",
                params![chore.id, run1_id, q_json],
            )
            .unwrap();
        }
        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Full provenance touches ~48 files (migration + storage + protocol/RPC + app views), above the 30-file limit"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run1_id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: "coord-3way-esc",
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: false,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        let queued = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("queued effort_escalation event");
        let evaluating = state
            .work_db
            .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
            .unwrap()
            .expect("evaluating effort_escalation event");
        state.bind_gatekeeper_event(Some(GatekeeperBinding {
            event_id: evaluating.id.clone(),
            spawn_token: "spawn-secret".into(),
        }));

        let reply = request(
            &state,
            json!({
                "type": "resolve_gatekeeper_event",
                "event_id": evaluating.id,
                "outcome": {
                    "situation": "Worker reported ~48 changed files for end-to-end work-item provenance without declaring a split.",
                    "decision": "Enact an ordered 3-way capability-boundary split.",
                    "reason": "Storage migration (~14 files), protocol/RPC (~16 files), and UI/CLI (~18 files) each fit comfortably under 25 files.",
                    "actions": ["Enacted 3-way prerequisite chain."]
                },
                "resolution": {
                    "outcome": "split",
                    "plan": {
                        "projected_file_count": 48,
                        "file_count_limit": 30,
                        "prerequisites": [
                            {
                                "name": "Persist work-item provenance columns in work-db",
                                "description": "Add migration, schema mappers, and storage tests for work-item provenance.",
                                "effort": "medium"
                            },
                            {
                                "name": "Expose work-item provenance over protocol and engine RPCs",
                                "description": "Thread persisted provenance fields through protocol types and engine work-item responses.",
                                "effort": "small"
                            }
                        ],
                        "remaining_description": "Render work-item provenance in CLI output and macOS detail views."
                    }
                }
            }),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
        assert_eq!(reply["detail"]["event"]["disposition"], "answered", "{reply}");

        // Live Run 1 was cancelled; pre-existing question was retired; no owner question remains open.
        assert_eq!(
            state.work_db.get_execution(&run1_id).unwrap().status,
            ExecutionStatus::Cancelled
        );
        let questions = state.work_db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, OperatorQuestionStatus::Withdrawn);
        assert_eq!(
            questions[0].withdrawn_reason.as_deref(),
            Some(OVER_LIMIT_AUTO_SPLIT_WITHDRAWN_REASON)
        );

        // Verify the 3-way chain: P1 (Ready) -> blocks P2 (Blocked/WaitingDependency) -> blocks original (Blocked/WaitingDependency).
        let direct_prereqs_of_orig = state.work_db.gating_prereqs_for(&chore.id).unwrap();
        assert_eq!(direct_prereqs_of_orig.len(), 1);
        let WorkItem::Chore(p2) = state.work_db.get_work_item(&direct_prereqs_of_orig[0]).unwrap() else {
            panic!("expected second prerequisite chore");
        };
        assert_eq!(p2.name, "Expose work-item provenance over protocol and engine RPCs");
        assert_eq!(p2.status, TaskStatus::Blocked);
        assert_eq!(p2.blocked_reason.as_deref(), Some("dependency"));
        assert!(p2.autostart);
        assert!(p2.description.contains("## Prerequisite context"));
        assert!(
            state
                .work_db
                .list_executions(Some(&p2.id))
                .unwrap()
                .iter()
                .any(|e| e.status == ExecutionStatus::WaitingDependency),
            "second piece must wait with a WaitingDependency continuation"
        );

        let direct_prereqs_of_p2 = state.work_db.gating_prereqs_for(&p2.id).unwrap();
        assert_eq!(direct_prereqs_of_p2.len(), 1);
        let WorkItem::Chore(p1) = state.work_db.get_work_item(&direct_prereqs_of_p2[0]).unwrap() else {
            panic!("expected first prerequisite chore");
        };
        assert_eq!(p1.name, "Persist work-item provenance columns in work-db");
        assert!(state.work_db.gating_prereqs_for(&p1.id).unwrap().is_empty());
        let p1_execs = state.work_db.list_executions(Some(&p1.id)).unwrap();
        assert!(
            !p1_execs.is_empty()
                && p1_execs.iter().all(|e| !matches!(
                    e.status,
                    ExecutionStatus::WaitingDependency | ExecutionStatus::Cancelled
                )),
            "first piece must have an execution scheduled for immediate dispatch: {p1_execs:?}"
        );

        let WorkItem::Chore(orig) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected original chore");
        };
        assert_eq!(orig.status, TaskStatus::Blocked);
        assert_eq!(orig.blocked_reason.as_deref(), Some("dependency"));
        assert!(orig.operator_question.is_none());
        assert!(orig.description.contains("- **Ordered prerequisite chain:**"));
        assert!(
            orig.description
                .contains("- **Retired earlier question:** `oq_open_split_3way`"),
            "{}",
            orig.description
        );

        // Digest entry records clickable links to BOTH created items and the parked original item.
        let digest = state
            .work_db
            .gatekeeper_digest_filtered(Some(&product.id), Some(&chore.id), 20)
            .unwrap();
        assert_eq!(digest.owner_pending_count, 0);
        let resolve_action = digest.events[0]
            .actions
            .iter()
            .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::ResolveEvent)
            .expect("resolve_event action");
        let detail_val: Value = serde_json::from_str(&resolve_action.detail_json).unwrap();
        let outcome_actions = detail_val["outcome"]["actions"].as_array().expect("outcome actions");
        let joined_actions = outcome_actions
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined_actions.contains(&format!("[{}](boss-work-item://reveal/", p1.name)),
            "digest outcome actions must link P1: {joined_actions}"
        );
        assert!(
            joined_actions.contains(&format!("[{}](boss-work-item://reveal/", p2.name)),
            "digest outcome actions must link P2: {joined_actions}"
        );
        assert!(
            joined_actions.contains(&format!("[{}](boss-work-item://reveal/", orig.name)),
            "digest outcome actions must link parked original item: {joined_actions}"
        );
    }
}

#[tokio::test]
async fn near_limit_clunky_split_card_is_allowed_and_owner_picking_split_enacts_the_split() {
    let (state, _dir, item) = fixture();
    let mut bypass = FileCountBypassSpec::new(34, 30);
    bypass.split_clunky_reason = Some(
        "Extracting the trait alone forces temporary adapter shims across 9 call sites that the second PR immediately deletes."
            .into(),
    );
    let answer_type = serde_json::to_value(OperatorAnswerType::CreatePrerequisiteTask {
        name: "Extract trait and temporary adapters".into(),
        brief: "Land the trait boundary and temporary call-site shims.".into(),
        file_count_bypass: Some(bypass),
        option_labels: Some(AnswerOptionLabels::split_or_bypass()),
        existing_id: None,
        existing_pr: None,
    })
    .unwrap();
    question(&state, &item, answer_type);

    let clunky_explanation = "\
Context:
The change touches 34 files against the 30-file limit (within 20%), and splitting requires temporary adapter shims that the second pull request deletes.
Split:
Create the prerequisite task for the trait extraction and park this item behind it.
Bypass limit:
Authorize up to 34 files in one pull request for this change only.
Recommendation:
Choose Bypass limit to avoid throwaway adapter churn.";

    let forward_reply = request(
        &state,
        resolution(json!({
            "outcome": "forward",
            "text": "Split this 34-file change into two pull requests, or grant a 34-file allowance?",
            "explanation": clunky_explanation
        })),
    )
    .await;
    assert_eq!(
        forward_reply["type"], "gatekeeper_event",
        "near-limit clunky split card with wired Split / Bypass limit buttons must be allowed: {forward_reply}"
    );

    // When the owner picks Split (Yes), the engine actually performs the split and records it.
    let open_cards = state.work_db.list_operator_questions(&item.id).unwrap();
    assert_eq!(open_cards.len(), 1);
    assert_eq!(open_cards[0].status, OperatorQuestionStatus::Open);
    let answered = state
        .work_db
        .answer_operator_question(
            &open_cards[0].question.id,
            boss_protocol::OperatorAnswer::YesNo { value: true },
        )
        .unwrap();
    let WorkItem::Chore(parked) = answered.item else {
        panic!("expected chore");
    };
    assert_eq!(parked.status, TaskStatus::Blocked);
    assert_eq!(parked.blocked_reason.as_deref(), Some("dependency"));
    assert!(
        parked
            .description
            .contains("## Prerequisite approved by the repo owner")
    );
    let prereqs = state.work_db.gating_prereqs_for(&item.id).unwrap();
    assert_eq!(prereqs.len(), 1);
    let WorkItem::Chore(created_prereq) = state.work_db.get_work_item(&prereqs[0]).unwrap() else {
        panic!("expected prerequisite chore");
    };
    assert_eq!(created_prereq.name, "Extract trait and temporary adapters");
    assert!(created_prereq.autostart);
}

#[tokio::test]
async fn over_limit_split_retires_only_split_question_and_leaves_unrelated_and_owner_only_cards_open() {
    // 1. Coordinator-enacted split leaves an unrelated owner-only card (complete_item_on_yes = 1)
    //    and an unrelated ordinary worker card open, while retiring an open split card.
    for (case, question_text, complete_on_yes, expect_retired) in [
        ("open_split_card", INCIDENT_QUESTION_TEXT, 0i64, true),
        (
            "unrelated_owner_only_card",
            "Close this chore without running another worker?",
            1i64,
            false,
        ),
        (
            "unrelated_worker_card",
            "Should telemetry use UTC or local timestamps?",
            0i64,
            false,
        ),
    ] {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, &format!("Split case {case}"));
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

        let q_id = format!("oq_{case}");
        {
            let conn = state.work_db.connect().unwrap();
            let q_json = serde_json::to_string(&OperatorQuestion {
                text: question_text.into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: "Context:\nDecision needed.\nYes:\nOption A.\nNo:\nOption B.\nRecommendation:\nYes."
                    .into(),
            })
            .unwrap();
            conn.execute(
                "INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, status, created_at, complete_item_on_yes)
                 VALUES (?1, ?2, ?3, ?4, 'open', '1', ?5)",
                params![q_id, chore.id, run1_id, q_json, complete_on_yes],
            )
            .unwrap();
        }

        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Projected ~36 files over 30-file limit"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run1_id,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: &format!("c1-esc-{case}"),
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: false,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        let queued = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("queued effort_escalation event");
        let evaluating = state
            .work_db
            .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
            .unwrap()
            .expect("evaluating effort_escalation event");
        state.bind_gatekeeper_event(Some(GatekeeperBinding {
            event_id: evaluating.id.clone(),
            spawn_token: "spawn-secret".into(),
        }));

        let reply = request(
            &state,
            json!({
                "type": "resolve_gatekeeper_event",
                "event_id": evaluating.id,
                "outcome": {
                    "situation": "Projected 36 files over 30-file limit.",
                    "decision": "Enact 2-way split.",
                    "reason": "Separate backend from UI.",
                    "actions": ["Enacted 2-way split."]
                },
                "resolution": {
                    "outcome": "split",
                    "plan": {
                        "projected_file_count": 36,
                        "file_count_limit": 30,
                        "prerequisites": [
                            {
                                "name": "Land backend routing half",
                                "description": "Implement backend routing for the change.",
                                "effort": "medium"
                            }
                        ]
                    }
                }
            }),
        )
        .await;
        assert_eq!(reply["type"], "gatekeeper_event", "{case}: {reply}");

        let questions = state.work_db.list_operator_questions(&chore.id).unwrap();
        let actual = questions
            .iter()
            .find(|q| q.question.id == q_id)
            .unwrap_or_else(|| panic!("missing question {q_id}"))
            .status
            .clone();
        let expected = if expect_retired {
            OperatorQuestionStatus::Withdrawn
        } else {
            OperatorQuestionStatus::Open
        };
        assert_eq!(actual, expected, "unexpected status for case `{case}`");
    }

    // 1b. Worker-declared auto-split on a non-parkable (in-review) item also leaves an
    //     unrelated open owner-only question untouched.
    {
        let (state, dir) = test_server_state();
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Auto-split with unrelated owner-only card");
        let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);
        {
            let conn = state.work_db.connect().unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/9999' WHERE id = ?1",
                [&chore.id],
            )
            .unwrap();
            let owner_only_q_json = serde_json::to_string(&OperatorQuestion {
                text: "Close this chore without running another worker?".into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation:
                    "Context:\nWork may already be done.\nYes:\nClose this chore.\nNo:\nResume.\nRecommendation:\nYes."
                        .into(),
            })
            .unwrap();
            conn.execute(
                "INSERT INTO operator_questions (id, work_item_id, execution_id, question_json, status, created_at, complete_item_on_yes)
                 VALUES ('oq_auto_owner_only_keep', ?1, NULL, ?2, 'open', '1', 1)",
                params![chore.id, owner_only_q_json],
            )
            .unwrap();
        }
        submit_over_limit_split_done(&state, &run1_id, &chore.id);
        let questions = state.work_db.list_operator_questions(&chore.id).unwrap();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question.id, "oq_auto_owner_only_keep");
        assert_eq!(
            questions[0].status,
            OperatorQuestionStatus::Open,
            "worker auto-split must leave unrelated owner-only card open"
        );
    }

    // 2. EnactSplit directly on an operator_question event whose pending card is owner-only
    //    (complete_item_on_yes, PerItemChoice, or bound --on-answer actions) must be refused as human_only.
    for case in ["complete_on_yes", "per_item_choice", "bound_action"] {
        let (state, _dir, item) = fixture();
        let answer_type = if case == "per_item_choice" {
            json!({
                "kind": "per_item_choice",
                "items": [{"id": "C1", "label": "Finding C1", "summary": "Detail"}],
                "choices": ["Confirm", "Fix"],
                "bulk_labels": ["Confirm all", "Fix all"]
            })
        } else {
            json!({"kind": "yes_no"})
        };
        question(&state, &item, answer_type);
        {
            let conn = state.work_db.connect().unwrap();
            if case == "complete_on_yes" {
                conn.execute(
                    "UPDATE operator_questions SET complete_item_on_yes = 1 WHERE work_item_id = ?1",
                    [&item.id],
                )
                .unwrap();
            } else if case == "bound_action" {
                let proposal_id = "prp_bound_split_guard";
                let exec_id: String = conn
                    .query_row(
                        "SELECT execution_id FROM gatekeeper_events WHERE id = 'gk_test'",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                let bound = boss_protocol::AnswerAction::parse("yes=merge spinyfin/mono#1").unwrap();
                let payload = json!({
                    "outcome": "blocked",
                    "summary": "Need owner action",
                    "answer_actions": [bound]
                })
                .to_string();
                conn.execute(
                    "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at)
                     VALUES (?1, ?2, ?3, 'run_done', ?4, 'idem-bound', 'applied', '1')",
                    params![proposal_id, exec_id, item.id, payload],
                )
                .unwrap();
                conn.execute(
                    "UPDATE operator_questions SET proposal_id = ?1 WHERE work_item_id = ?2",
                    params![proposal_id, item.id],
                )
                .unwrap();
                conn.execute(
                    "UPDATE gatekeeper_events SET proposal_id = ?1 WHERE id = 'gk_test'",
                    [proposal_id],
                )
                .unwrap();
            }
        }

        let reply = request(
            &state,
            resolution(json!({
                "outcome": "split",
                "plan": {
                    "projected_file_count": 36,
                    "file_count_limit": 30,
                    "prerequisites": [
                        {
                            "name": "Extract first half",
                            "description": "Land the first half.",
                            "effort": "small"
                        }
                    ]
                }
            })),
        )
        .await;
        assert_eq!(
            reply["type"], "gatekeeper_rejected",
            "owner-only case `{case}` must be refused: {reply}"
        );
        assert_eq!(
            reply["reason"], "human_only",
            "owner-only case `{case}` must be refused as human_only: {reply}"
        );
    }
}

#[tokio::test]
async fn enact_split_is_exempt_from_consecutive_autonomous_resolution_cap() {
    let (state, dir) = test_server_state();
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
    let product = create_test_product(&state.work_db);
    let chore = create_chore_with_repo(&state, &product.id, "Split after two prior autonomous resolutions");
    let run1_id = start_running_chore_execution(&state, &dir, &chore.id, 1);

    let esc_payload = json!({
        "requested_level": "large",
        "reason": "Projected ~38 files over 30-file limit"
    })
    .to_string();
    state
        .work_db
        .submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &run1_id,
                work_item_id: &chore.id,
                kind: ProposalKind::EffortEscalation,
                payload_json: &esc_payload,
                idempotency_key: "c2-cap-esc",
            },
            ProposalApplyFlags {
                auto_apply_effort_escalation: false,
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

    let queued = state
        .work_db
        .get_active_gatekeeper_event_for_item(&chore.id)
        .unwrap()
        .expect("queued effort_escalation event");
    let evaluating = state
        .work_db
        .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
        .unwrap()
        .expect("evaluating effort_escalation event");
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: evaluating.id.clone(),
        spawn_token: "spawn-secret".into(),
    }));

    // Seed two prior consecutive autonomous resolutions (hitting MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS = 2)
    // before resolving with EnactSplit.
    {
        let conn = state.work_db.connect().unwrap();
        for idx in 1..=2 {
            conn.execute(
                "INSERT INTO gatekeeper_events
                 (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json,
                  task_snapshot_updated_at, task_description_sha256, state, disposition,
                  decision_summary, created_at, resolved_at)
                 VALUES (?1, ?2, ?3, ?4, 'declared_blocked', '{}', '1', 'sha', 'resolved', 'answered',
                         'Prior autonomous resolution', ?5, ?5)",
                params![
                    format!("gk_prior_auto_{idx}"),
                    chore.id,
                    chore.product_id,
                    format!("exec_prior_{idx}"),
                    format!("{idx}"),
                ],
            )
            .unwrap();
        }
    }

    let reply = request(
        &state,
        json!({
            "type": "resolve_gatekeeper_event",
            "event_id": evaluating.id,
            "outcome": {
                "situation": "Projected 38 files after two earlier autonomous resolutions.",
                "decision": "Enact 2-way split atomically.",
                "reason": "Engine-validated split is exempt from the autonomous resolution cap.",
                "actions": ["Enacted 2-way split."]
            },
            "resolution": {
                "outcome": "split",
                "plan": {
                    "projected_file_count": 38,
                    "file_count_limit": 30,
                    "prerequisites": [
                        {
                            "name": "Extract core storage layer",
                            "description": "Land storage layer first.",
                            "effort": "medium"
                        }
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(
        reply["type"], "gatekeeper_event",
        "EnactSplit must succeed even at MAX_CONSECUTIVE_AUTONOMOUS_RESOLUTIONS: {reply}"
    );
    assert_eq!(state.work_db.gating_prereqs_for(&chore.id).unwrap().len(), 1);
}

#[tokio::test]
async fn enact_split_reusing_active_second_prerequisite_releases_its_reaped_execution_and_checks_operator_edits() {
    let make_plan = || boss_protocol::GatekeeperSplitPlan {
        projected_file_count: 45,
        file_count_limit: 30,
        prerequisites: vec![
            boss_protocol::GatekeeperSplitPiece {
                name: "Persist provenance columns".into(),
                description: "Add schema and storage support.".into(),
                effort: Some(boss_protocol::EffortLevel::Small),
            },
            boss_protocol::GatekeeperSplitPiece {
                name: "Expose provenance over RPC".into(),
                description: "Thread provenance over protocol and RPC.".into(),
                effort: Some(boss_protocol::EffortLevel::Small),
            },
        ],
        remaining_description: Some("Render provenance in UI.".into()),
    };
    let make_outcome = || boss_protocol::GatekeeperOutcome {
        situation: "Projected 45 files over 30-file limit.".into(),
        decision: "Enact 3-way split reusing existing second prerequisite.".into(),
        reason: "Separates storage, RPC, and UI cleanly.".into(),
        actions: vec!["Enacted 3-way split.".into()],
    };

    // 1. Operator edit on a matched existing prerequisite supersedes the split event.
    {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Full 3-way feature (superseded)");
        let run_orig = start_running_chore_execution(&state, &dir, &chore.id, 1);
        let existing_p2 = create_chore_with_repo(&state, &product.id, "Expose provenance over RPC");

        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Projected ~45 files over 30-file limit"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run_orig,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: "c3-superseded-esc",
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: false,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        let queued = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("queued effort_escalation event");
        let evaluating = state
            .work_db
            .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
            .unwrap()
            .expect("evaluating effort_escalation event");
        {
            let conn = state.work_db.connect().unwrap();
            conn.execute(
                "INSERT INTO gatekeeper_event_operator_edits (gatekeeper_event_id, work_item_id)
                 VALUES (?1, ?2)",
                params![evaluating.id, existing_p2.id],
            )
            .unwrap();
        }
        let binding = GatekeeperBinding {
            event_id: evaluating.id.clone(),
            spawn_token: "spawn-secret".into(),
        };
        let err = state
            .work_db
            .resolve_structured_gatekeeper_event_with_effects(
                &binding,
                &make_outcome(),
                boss_protocol::GatekeeperResolution::EnactSplit { plan: make_plan() },
            )
            .expect_err("operator edit on reused prerequisite must refuse");
        let refusal = err
            .downcast_ref::<boss_work_db::gatekeeper_guard::GatekeeperError>()
            .expect("typed refusal");
        assert_eq!(refusal.reason, boss_protocol::GatekeeperRefusal::SupersededByOperator);
    }

    // 2. Reusing an active second prerequisite cancels its execution and includes it in release_execution_ids.
    {
        let (state, dir) = test_server_state();
        state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));
        let product = create_test_product(&state.work_db);
        let chore = create_chore_with_repo(&state, &product.id, "Full 3-way feature");
        let run_orig = start_running_chore_execution(&state, &dir, &chore.id, 1);

        let existing_p2 = create_chore_with_repo(&state, &product.id, "Expose provenance over RPC");
        let run_p2 = start_running_chore_execution(&state, &dir, &existing_p2.id, 2);

        let esc_payload = json!({
            "requested_level": "large",
            "reason": "Projected ~45 files over 30-file limit"
        })
        .to_string();
        state
            .work_db
            .submit_worker_proposal_with_apply_flags(
                SubmitWorkerProposalInput {
                    execution_id: &run_orig,
                    work_item_id: &chore.id,
                    kind: ProposalKind::EffortEscalation,
                    payload_json: &esc_payload,
                    idempotency_key: "c3-reuse-esc",
                },
                ProposalApplyFlags {
                    auto_apply_effort_escalation: false,
                    background_coordinator: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        let queued = state
            .work_db
            .get_active_gatekeeper_event_for_item(&chore.id)
            .unwrap()
            .expect("queued effort_escalation event");
        let evaluating = state
            .work_db
            .mark_gatekeeper_event_evaluating(&queued.id, Some("spawn-secret"))
            .unwrap()
            .expect("evaluating effort_escalation event");
        let binding = GatekeeperBinding {
            event_id: evaluating.id.clone(),
            spawn_token: "spawn-secret".into(),
        };

        let effects = state
            .work_db
            .resolve_structured_gatekeeper_event_with_effects(
                &binding,
                &make_outcome(),
                boss_protocol::GatekeeperResolution::EnactSplit { plan: make_plan() },
            )
            .expect("3-way split reusing active second prerequisite must succeed");

        assert_eq!(
            state.work_db.get_execution(&run_p2).unwrap().status,
            ExecutionStatus::Cancelled,
            "active second prerequisite's execution must be cancelled when gated behind piece 1"
        );
        assert!(
            effects.release_execution_ids.contains(&run_orig),
            "original execution must be released: {:?}",
            effects.release_execution_ids
        );
        assert!(
            effects.release_execution_ids.contains(&run_p2),
            "reaped active second prerequisite execution must be released: {:?}",
            effects.release_execution_ids
        );
        let unique: std::collections::HashSet<&str> =
            effects.release_execution_ids.iter().map(String::as_str).collect();
        assert_eq!(
            unique.len(),
            effects.release_execution_ids.len(),
            "release_execution_ids must be deduplicated: {:?}",
            effects.release_execution_ids
        );
    }
}
