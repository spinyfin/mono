//! Owner-approved CI check re-run tests.

use super::*;

const OWNER_CI_RERUN_EXPLANATION: &str = "\
Context:\n\
The macOS app test check failed on pull request 42 with an unrelated test flake.\n\
Yes:\n\
Re-run the failed macOS app test check on this commit and return the pull request to review.\n\
No:\n\
Keep investigating and fix the failure in code.\n\
Recommendation:\n\
Choose Yes to re-run the failed check once on this commit.";

const OWNER_CI_HEAD_SHA: &str = "a08dce24881dbd215888709f7aab822326a84ae2";
const OWNER_CI_HEAD_SHA_MOVED: &str = "b19edf35992ece326999810a8bbc933437b95bf3";

fn set_probe_head_sha(fx: &BgCiFixture, sha: &str) {
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some(sha.into());
    }
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?1 WHERE pr_url = ?2",
            params![sha, fx.pr_url],
        )
        .unwrap();
}

#[tokio::test]
async fn owner_approved_ci_rerun_executes_retry_directly_records_card_and_timeline_and_returns_pr_to_review_without_dispatching_worker()
 {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![
            bk_failure("buildkite/mono/mac-app-build", "job-mac-flake"),
            bk_failure("buildkite/mono/checks", "job-other"),
        ],
        vec![
            bk_job("job-mac-flake", "mac-app-build", "empiricist", 1),
            bk_job("job-other", "checks", "empiricist", 1),
        ],
    );
    set_probe_head_sha(&fx, OWNER_CI_HEAD_SHA);
    // `create_revision` auto-mints an initial `ready` execution; retire it to
    // match a real `declared_blocked` CI-fix revision whose worker has ended.
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();
    let parent_id = fx.item.parent_task_id.clone().expect("PR owner parent");

    // 1. Without an owner approval, the background coordinator is still refused
    //    on deterministic test failures.
    let refused = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Suspected unrelated flake without owner approval"
        }))
        .await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "non_infra_failure", "{refused}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2. Gatekeeper raises a Yes/No owner card bound to that exact check and head commit.
    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner whether to re-run failed macOS app test"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": OWNER_CI_HEAD_SHA,
                    "job": "buildkite/mono/mac-app-build",
                    "reason": "Owner-approved flake re-run"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    assert_eq!(raised["detail"]["event"]["disposition"], "raised_card");

    let questions = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap();
    assert_eq!(questions.len(), 1);
    let card_id = questions[0].question.id.clone();
    assert_eq!(questions[0].status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.pr_url.as_str()),
        Some(fx.pr_url.as_str())
    );
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.head_sha.as_str()),
        Some(OWNER_CI_HEAD_SHA)
    );
    assert_eq!(
        questions[0].ci_rerun_on_yes.as_ref().map(|s| s.job.as_str()),
        Some("buildkite/mono/mac-app-build")
    );

    let execs_before = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    let mut reconcile_sub = fx.state.event_bus.subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::PrReconcileRequested,
    ));

    // 3. Repo owner answers Yes on the card.
    fx.state.set_bg_coordinator_pid(None);
    let answered = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");

    // Engine executed the re-run itself for ONLY the approved check, without
    // retrying the sibling check or dispatching any worker.
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-mac-flake"]);
    let execs_after = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    assert_eq!(
        execs_after, execs_before,
        "owner-approved CI re-run must not dispatch a credential-less worker"
    );

    // Revision returned to `in_review` and PR reconcile was triggered.
    let boss_protocol::WorkItem::Task(updated_rev) = fx.state.work_db.get_work_item(&fx.item.id).unwrap() else {
        panic!("expected task/revision");
    };
    assert_eq!(updated_rev.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(updated_rev.blocked_reason, None);
    assert!(updated_rev.description.contains("## Repo owner approval"));

    let bus_event = tokio::time::timeout(std::time::Duration::from_secs(2), reconcile_sub.recv())
        .await
        .expect("PrReconcileRequested event")
        .expect("event bus open");
    assert!(
        matches!(bus_event, boss_event_bus::Event::PrReconcileRequested { ref pr_url } if pr_url == &fx.pr_url),
        "expected PrReconcileRequested for {}, got {bus_event:?}",
        fx.pr_url
    );

    // Card classification recorded on the PR owner card preserving true
    // `deterministic` verdict (never relabeled as infra or success).
    let boss_protocol::WorkItem::Chore(updated_parent) = fx.state.work_db.get_work_item(&parent_id).unwrap() else {
        panic!("expected chore");
    };
    assert!(
        updated_parent.ci_failure_classifications.iter().any(|c| {
            c.job_id == "job-mac-flake"
                && c.verdict == "deterministic"
                && c.decision == "retried"
                && c.matched_signature.as_deref() == Some(boss_protocol::OWNER_APPROVED_CI_RETRY_SIGNATURE)
                && c.retry_job_id.as_deref() == Some("job-mac-flake-retry")
                && c.summary_line().contains("Owner approved CI re-run")
        }),
        "PR card must carry the owner-approved retry classification: {:?}",
        updated_parent.ci_failure_classifications
    );

    // Gatekeeper audit timeline carries the succeeded `retry_ci_job` action.
    let digest = fx
        .state
        .work_db
        .gatekeeper_digest_filtered(None, Some(&fx.item.id), 10)
        .unwrap();
    let event_detail = digest
        .events
        .iter()
        .find(|e| e.event.id == "gk_ci")
        .expect("gk_ci in timeline digest");
    let retry_action = event_detail
        .actions
        .iter()
        .find(|a| a.action_kind == GatekeeperActionKind::RetryCiJob)
        .expect("retry_ci_job action in gatekeeper timeline");
    let detail: Value = serde_json::from_str(&retry_action.detail_json).unwrap();
    assert_eq!(detail["status"], "succeeded");
    assert_eq!(detail["approved_by"], "human");
    assert_eq!(detail["owner_question_id"], card_id);
    assert_eq!(detail["head_sha"], OWNER_CI_HEAD_SHA);
    assert_eq!(detail["job_id"], "job-mac-flake");
    assert_eq!(detail["retry_job_id"], "job-mac-flake-retry");
    assert_eq!(detail["verdict"], "deterministic");
    assert!(
        retry_action
            .detail_summary()
            .as_deref()
            .is_some_and(|s| s.contains("owner-approved")),
        "timeline summary should note owner approval: {:?}",
        retry_action.detail_summary()
    );

    // 4. Idempotent repeat Yes must not trigger a second Buildkite retry.
    let repeat = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(repeat["type"], "work_item_updated", "{repeat}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn owner_approved_ci_rerun_enforces_head_sha_bound_no_answer_and_human_only_guard() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    set_probe_head_sha(&fx, OWNER_CI_HEAD_SHA);
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();

    // Abbreviated head SHAs are rejected immediately at card creation.
    let short_sha = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Try abbreviated head sha"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": "a08dce24",
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(short_sha["type"], "gatekeeper_rejected", "{short_sha}");
    assert_eq!(short_sha["reason"], "invalid_resolution", "{short_sha}");

    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner about re-running test check"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": OWNER_CI_HEAD_SHA,
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    let card_id = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0]
        .question
        .id
        .clone();

    // 1. Human-only guard: non-human actors (coordinator tier, worker peer with
    //    `worker_rpc_tier` off reaching `handle_operator_question`, and direct
    //    DB `engine` actor) answering Yes are all refused, with no provider
    //    call and the card remaining Open.
    let coord_denied = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(coord_denied["type"], "worker_tier_denied", "{coord_denied}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    let worker_pid = std::process::id() as libc::pid_t;
    fx.state.set_bg_coordinator_pid(None);
    fx.state.feature_flags.set("worker_rpc_tier", false).unwrap();
    fx.state.worker_registry.register(worker_pid, "exec_test_worker");
    let non_human = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    fx.state.worker_registry.unregister(worker_pid);
    fx.state.feature_flags.set("worker_rpc_tier", true).unwrap();
    assert_eq!(non_human["type"], "operator_question_error", "{non_human}");
    assert_eq!(non_human["error"]["code"], "validation_failed", "{non_human}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open,
        "non-human Yes must leave the card Open"
    );
    let db_err = fx
        .state
        .work_db
        .answer_operator_question_with_flags(
            &card_id,
            boss_protocol::OperatorAnswer::YesNo { value: true },
            fx.state.pr_state_checker.as_ref(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            boss_work_db::AnswerFlags {
                suppress_start: false,
                candidate_decisions: true,
                classified_routing: true,
                owner_approved_ci_rerun: true,
                post_merge_pr_metadata_followup_completion: true,
            },
        )
        .unwrap_err();
    assert!(
        db_err.to_string().contains("requires the repo owner"),
        "DB ci_rerun arm must also enforce human-only guard: {db_err:#}"
    );
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open,
    );

    // 2. Moving the PR head to a newer commit refuses owner Yes without retrying
    //    Buildkite, withdraws the stale card with a timeline note, and returns
    //    the item to in_review so CI and the gatekeeper can re-evaluate.
    set_probe_head_sha(&fx, OWNER_CI_HEAD_SHA_MOVED);
    fx.state.set_bg_coordinator_pid(None);
    let moved_head = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(moved_head["type"], "operator_question_error", "{moved_head}");
    assert_eq!(moved_head["error"]["code"], "validation_failed", "{moved_head}");
    assert!(
        moved_head["error"]["message"]
            .as_str()
            .unwrap()
            .contains(OWNER_CI_HEAD_SHA_MOVED),
        "{moved_head}"
    );
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Withdrawn,
        "stale card must be withdrawn when head moved so the item is not stuck"
    );
    let boss_protocol::WorkItem::Task(after_retire) = fx.state.work_db.get_work_item(&fx.item.id).unwrap() else {
        panic!("expected task/revision");
    };
    assert_eq!(after_retire.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(after_retire.blocked_reason, None);
    let digest = fx
        .state
        .work_db
        .gatekeeper_digest_filtered(None, Some(&fx.item.id), 10)
        .unwrap();
    let event_detail = digest
        .events
        .iter()
        .find(|e| e.event.id == "gk_ci")
        .expect("gk_ci in timeline digest");
    assert!(
        event_detail
            .actions
            .iter()
            .any(|a| a.action_kind == GatekeeperActionKind::WriteNotes
                && a.detail_json.contains(OWNER_CI_HEAD_SHA_MOVED)),
        "retiring a stale card must record a timeline note: {:?}",
        event_detail.actions
    );

    // 3. Answering No on a fresh bound card does not call Buildkite and resumes
    //    the worker so it fixes the test.
    let fx_no = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    set_probe_head_sha(&fx_no, OWNER_CI_HEAD_SHA);
    let no_card_id = raise_owner_rerun_card(&fx_no).await;
    fx_no.state.set_bg_coordinator_pid(None);
    let execs_before = fx_no.state.work_db.list_executions(Some(&fx_no.item.id)).unwrap().len();
    let declined = fx_no
        .send(json!({
            "type": "answer_operator_question",
            "id": no_card_id,
            "answer": {"kind": "yes_no", "value": false}
        }))
        .await;
    assert_eq!(declined["type"], "work_item_updated", "{declined}");
    assert_eq!(fx_no.retry_calls.load(Ordering::SeqCst), 0);
    let execs_after = fx_no.state.work_db.list_executions(Some(&fx_no.item.id)).unwrap().len();
    assert!(
        execs_after > execs_before,
        "declining flake re-run with No should resume worker investigation"
    );
}

#[tokio::test]
async fn bg_coordinator_ci_retry_honors_unused_structured_owner_approval_once_and_refuses_prose_or_mismatched_scope() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![
            bk_failure("buildkite/mono/mac-app-build", "job-mac-flake"),
            bk_failure("buildkite/mono/checks", "job-other"),
        ],
        vec![
            bk_job("job-mac-flake", "mac-app-build", "empiricist", 1),
            bk_job("job-other", "checks", "empiricist", 1),
        ],
    );

    // 1. Prose approval in the task description without a structured human-answered
    //    `ci_rerun_on_yes` card must still be refused as NonInfraFailure.
    {
        let conn = fx.state.work_db.connect().unwrap();
        let new_desc = format!("{}\n\n## Repo owner approval\nAnswer: Yes", fx.item.description);
        let new_sha = boss_work_db::gatekeeper::task_description_sha256(&new_desc);
        conn.execute(
            "UPDATE tasks SET description = ?2 WHERE id = ?1",
            params![fx.item.id, new_desc],
        )
        .unwrap();
        conn.execute(
            "UPDATE gatekeeper_events SET task_description_sha256 = ?1 WHERE id = 'gk_ci'",
            params![new_sha],
        )
        .unwrap();
    }
    let prose_only = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Brief prose mentions approval"
        }))
        .await;
    assert_eq!(prose_only["type"], "gatekeeper_rejected", "{prose_only}");
    assert_eq!(prose_only["reason"], "non_infra_failure", "{prose_only}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2. Seed an answered human `ci_rerun_on_yes` card whose retry has not yet
    //    executed (e.g. a recovery turn after an earlier failure).
    {
        let conn = fx.state.work_db.connect().unwrap();
        let q = boss_protocol::OperatorQuestion {
            text: "Re-run the failed macOS app test on PR #42 as an unrelated flake?".into(),
            explanation: OWNER_CI_RERUN_EXPLANATION.into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
        };
        let spec = boss_protocol::CiRerunOnYes {
            pr_url: fx.pr_url.clone(),
            head_sha: "sha-head-42".into(),
            job: "buildkite/mono/mac-app-build".into(),
            reason: Some("Owner-approved flake re-run".into()),
        };
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status,
             answer_json, answered_by, answered_at, created_at, gatekeeper_event_id, complete_item_on_yes, ci_rerun_json)
             VALUES ('oq_approved_1', ?1, NULL, NULL, ?2, 'answered', ?3, 'human', strftime('%s', 'now'),
             strftime('%s', 'now'), 'gk_ci', 0, ?4)",
            params![
                fx.item.id,
                serde_json::to_string(&q).unwrap(),
                serde_json::to_string(&boss_protocol::OperatorAnswer::YesNo { value: true }).unwrap(),
                serde_json::to_string(&spec).unwrap(),
            ],
        )
        .unwrap();
    }

    // 2a. Different check on the same head is still refused.
    let wrong_check = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/checks",
            "reason": "Different check than approved"
        }))
        .await;
    assert_eq!(wrong_check["type"], "gatekeeper_rejected", "{wrong_check}");
    assert_eq!(wrong_check["reason"], "non_infra_failure", "{wrong_check}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2b. Different head commit for the same check is still refused.
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-99".into());
    }
    let wrong_head = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Head commit changed"
        }))
        .await;
    assert_eq!(wrong_head["type"], "gatekeeper_rejected", "{wrong_head}");
    assert_eq!(wrong_head["reason"], "non_infra_failure", "{wrong_head}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 2c. Exact check and exact head commit succeeds ONCE.
    {
        let mut map = fx.probes.lock().unwrap();
        map.get_mut(&fx.pr_url).unwrap().head_ref_oid = Some("sha-head-42".into());
    }
    let approved_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Executing owner-approved re-run on sha-head-42"
        }))
        .await;
    assert_eq!(approved_retry["type"], "ci_job_retried", "{approved_retry}");
    assert_eq!(approved_retry["receipt"]["job_id"], "job-mac-flake");
    assert_eq!(approved_retry["receipt"]["classification_verdict"], "deterministic");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);

    // 2d. A second retry attempt is refused (the approval is single-use and the
    //     per-head retry bound is already spent).
    let second_try = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Trying to reuse consumed owner approval"
        }))
        .await;
    assert_eq!(second_try["type"], "gatekeeper_rejected", "{second_try}");
    assert_eq!(second_try["reason"], "rate_limited", "{second_try}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn owner_approved_ci_rerun_kill_switch_disables_card_binding_and_coordinator_override() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    set_probe_head_sha(&fx, OWNER_CI_HEAD_SHA);
    fx.state
        .feature_flags
        .set(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG, false)
        .unwrap();

    // 1. Raising a bound card is refused while the kill switch is off.
    let blocked_raise = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Try raising CI rerun card while kill switch is off"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": OWNER_CI_HEAD_SHA,
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(blocked_raise["type"], "gatekeeper_rejected", "{blocked_raise}");
    assert_eq!(blocked_raise["reason"], "human_only", "{blocked_raise}");

    // 2. With the kill switch off, an answered human `ci_rerun_on_yes` card
    //    does NOT let `retry_ci_job` bypass `NonInfraFailure`.
    {
        let conn = fx.state.work_db.connect().unwrap();
        let q = boss_protocol::OperatorQuestion {
            text: "Re-run the failed macOS app test on PR #42 as an unrelated flake?".into(),
            explanation: OWNER_CI_RERUN_EXPLANATION.into(),
            answer_type: boss_protocol::OperatorAnswerType::YesNo,
        };
        let spec = boss_protocol::CiRerunOnYes {
            pr_url: fx.pr_url.clone(),
            head_sha: OWNER_CI_HEAD_SHA.into(),
            job: "buildkite/mono/mac-app-build".into(),
            reason: Some("Owner-approved flake re-run".into()),
        };
        conn.execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status,
             answer_json, answered_by, answered_at, created_at, gatekeeper_event_id, complete_item_on_yes, ci_rerun_json)
             VALUES ('oq_approved_off', ?1, NULL, NULL, ?2, 'answered', ?3, 'human', strftime('%s', 'now'),
             strftime('%s', 'now'), 'gk_ci', 0, ?4)",
            params![
                fx.item.id,
                serde_json::to_string(&q).unwrap(),
                serde_json::to_string(&boss_protocol::OperatorAnswer::YesNo { value: true }).unwrap(),
                serde_json::to_string(&spec).unwrap(),
            ],
        )
        .unwrap();
    }
    let blocked_retry = fx
        .send(json!({
            "type": "retry_ci_job",
            "pr": "mono#42",
            "job": "buildkite/mono/mac-app-build",
            "reason": "Should not bypass NonInfraFailure while kill switch is off"
        }))
        .await;
    assert_eq!(blocked_retry["type"], "gatekeeper_rejected", "{blocked_retry}");
    assert_eq!(blocked_retry["reason"], "non_infra_failure", "{blocked_retry}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);

    // 3. With the kill switch off, owner Yes on an already-open bound card
    //    follows the previous resume behaviour without calling the provider.
    let fx_resume = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    set_probe_head_sha(&fx_resume, OWNER_CI_HEAD_SHA);
    let card_id = raise_owner_rerun_card(&fx_resume).await;
    fx_resume
        .state
        .feature_flags
        .set(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG, false)
        .unwrap();
    fx_resume.state.set_bg_coordinator_pid(None);
    let execs_before = fx_resume
        .state
        .work_db
        .list_executions(Some(&fx_resume.item.id))
        .unwrap()
        .len();
    let resumed = fx_resume
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(resumed["type"], "work_item_updated", "{resumed}");
    assert_eq!(fx_resume.retry_calls.load(Ordering::SeqCst), 0);
    let execs_after = fx_resume
        .state
        .work_db
        .list_executions(Some(&fx_resume.item.id))
        .unwrap()
        .len();
    assert!(
        execs_after > execs_before,
        "flag-off Yes on an existing bound card must follow previous resume behaviour"
    );
}

async fn raise_owner_rerun_card(fx: &BgCiFixture) -> String {
    set_probe_head_sha(fx, OWNER_CI_HEAD_SHA);
    fx.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
            [&fx.item.id],
        )
        .unwrap();
    let raised = fx
        .send(json!({
            "type": "resolve_gatekeeper_event",
            "event_id": "gk_ci",
            "outcome": placeholder_outcome("Ask owner about re-running test check"),
            "resolution": {
                "outcome": "raise_card",
                "on_item": fx.item.id,
                "question": {
                    "text": "Re-run the failed macOS app test on PR #42 as an unrelated flake?",
                    "explanation": OWNER_CI_RERUN_EXPLANATION,
                    "answer_type": {"kind": "yes_no"}
                },
                "complete_item_on_yes": false,
                "retry_ci_on_yes": {
                    "pr_url": "mono#42",
                    "head_sha": OWNER_CI_HEAD_SHA,
                    "job": "buildkite/mono/mac-app-build"
                }
            }
        }))
        .await;
    assert_eq!(raised["type"], "gatekeeper_event", "{raised}");
    fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0]
        .question
        .id
        .clone()
}

#[tokio::test(start_paused = true)]
async fn owner_approved_ci_rerun_provider_timeout_closes_reservation_so_the_owner_can_answer_yes_again() {
    let fx = BgCiFixture::with_behavior(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
        Arc::new(ReaderBehavior {
            retry_delay: true,
            ..Default::default()
        }),
    );
    let card_id = raise_owner_rerun_card(&fx).await;
    fx.state.set_bg_coordinator_pid(None);
    let yes = json!({
        "type": "answer_operator_question",
        "id": card_id,
        "answer": {"kind": "yes_no", "value": true}
    });
    let timed_out = fx.send(yes.clone()).await;
    assert_eq!(timed_out["type"], "work_error", "{timed_out}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Open
    );
    assert_eq!(
        fx.state.work_db.owner_question_ci_retry_action(&card_id).unwrap(),
        None,
        "a timed-out owner retry must not leave a pending reservation"
    );
    // A second Yes is not refused as "already used": it reaches the provider again.
    let again = fx.send(yes).await;
    assert_eq!(again["type"], "work_error", "{again}");
    assert!(!again.to_string().contains("already requested"), "{again}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn owner_approved_ci_rerun_resumes_open_card_whose_retry_already_succeeded_without_calling_the_provider() {
    let fx = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    );
    let card_id = raise_owner_rerun_card(&fx).await;
    let question = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].clone();
    // The provider retry succeeded, but the answer transaction never landed.
    let action_id = fx
        .state
        .work_db
        .reserve_owner_approved_ci_retry(
            question.gatekeeper_event_id.as_deref(),
            &question.work_item_id,
            &card_id,
            &boss_work_db::OwnerCiRetryTarget {
                pr_url: &fx.pr_url,
                head_sha: OWNER_CI_HEAD_SHA,
                job_key: "mac-app-build",
                build_scope: None,
            },
            json!({}),
        )
        .unwrap()
        .expect("action reserved");
    fx.state
        .work_db
        .complete_gatekeeper_ci_retry(
            &action_id,
            json!({"status": "succeeded", "retry_job_id": "job-mac-flake-retry"}),
        )
        .unwrap();

    fx.state.set_bg_coordinator_pid(None);
    let answered = fx
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx.state.work_db.list_operator_questions(&fx.item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Answered
    );
}

#[tokio::test]
async fn owner_approved_ci_rerun_satisfies_already_running_check_and_ignores_infra_flag() {
    // 1. Approved check is already running in Buildkite (e.g. owner clicked Rebuild
    //    or an earlier timed-out retry actually reached the provider): Yes records
    //    the answer and returns the item to in_review without a provider call.
    let mut running_job = bk_job("job-mac-flake", "mac-app-build", "empiricist", 1);
    running_job.outcome.state = "running".into();
    let fx_running = BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![running_job],
    );
    let card_id = raise_owner_rerun_card(&fx_running).await;
    fx_running.state.set_bg_coordinator_pid(None);
    let answered = fx_running
        .send(json!({
            "type": "answer_operator_question",
            "id": card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");
    assert_eq!(fx_running.retry_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        fx_running
            .state
            .work_db
            .list_operator_questions(&fx_running.item.id)
            .unwrap()[0]
            .status,
        boss_protocol::OperatorQuestionStatus::Answered
    );
    let boss_protocol::WorkItem::Task(updated_running) =
        fx_running.state.work_db.get_work_item(&fx_running.item.id).unwrap()
    else {
        panic!("expected task/revision");
    };
    assert_eq!(updated_running.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(updated_running.blocked_reason, None);

    // 2. With `bg_coordinator_infra_ci_rerun` OFF and sibling checks still in flight,
    //    the owner approval path still discovers the failed check from `probe.pr_checks`
    //    and executes the re-run.
    let fx_in_flight = BgCiFixture::with_behavior(
        DETERMINISTIC_TEST_LOG,
        vec![],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
        Arc::new(ReaderBehavior {
            ci_in_flight: true,
            ..Default::default()
        }),
    );
    fx_in_flight
        .state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG, false)
        .unwrap();
    let in_flight_card_id = raise_owner_rerun_card(&fx_in_flight).await;
    {
        let mut map = fx_in_flight.probes.lock().unwrap();
        let probe = map.get_mut(&fx_in_flight.pr_url).unwrap();
        probe.pr_checks = vec![
            boss_observation_contracts::PrHeadCheck::builder()
                .name("buildkite/mono/mac-app-build")
                .state("failed")
                .status_label("failed")
                .conclusion("FAILURE")
                .target_url("https://buildkite.com/spinyfin/mono/builds/9001#job-mac-flake")
                .build(),
            boss_observation_contracts::PrHeadCheck::builder()
                .name("buildkite/mono/checks")
                .state("pending")
                .status_label("running")
                .target_url("https://buildkite.com/spinyfin/mono/builds/9001#job-other")
                .build(),
        ];
    }
    fx_in_flight.state.set_bg_coordinator_pid(None);
    let answered_in_flight = fx_in_flight
        .send(json!({
            "type": "answer_operator_question",
            "id": in_flight_card_id,
            "answer": {"kind": "yes_no", "value": true}
        }))
        .await;
    assert_eq!(answered_in_flight["type"], "work_item_updated", "{answered_in_flight}");
    assert_eq!(fx_in_flight.retry_calls.load(Ordering::SeqCst), 1);
    assert_eq!(*fx_in_flight.retried_job_ids.lock().unwrap(), vec!["job-mac-flake"]);
}

const RETRY_OPTION: &str = "Retry the macOS check now";
const UNDEPEND_OPTION: &str = "Remove the backwards dependency on the investigation chore";
const PARK_OPTION: &str = "Park this change for now";

fn worker_choice_answer_type() -> boss_protocol::OperatorAnswerType {
    serde_json::from_value(json!({
        "kind": "multiple_choice",
        "choices": [UNDEPEND_OPTION, RETRY_OPTION, PARK_OPTION],
        "options": [
            {"label": UNDEPEND_OPTION, "disposition": "resume"},
            {"label": RETRY_OPTION, "disposition": "retry_ci"},
            {"label": PARK_OPTION, "disposition": "park"}
        ]
    }))
    .unwrap()
}

fn worker_choice_question() -> boss_protocol::OperatorQuestion {
    boss_protocol::OperatorQuestion {
        text: "How should the failed macOS check on pull request 42 be handled?".into(),
        explanation: format!(
            "Context:\nThe macOS check failed and the item still lists a backwards dependency.\n\
             {UNDEPEND_OPTION}:\nWork starts again without that dependency.\n\
             {RETRY_OPTION}:\nOnly the failed macOS check runs again.\n\
             {PARK_OPTION}:\nNothing runs until the change is resumed.\n\
             Recommendation:\nI recommend retrying because the failure looks unrelated."
        ),
        answer_type: worker_choice_answer_type(),
    }
}

/// Seed a worker's multiple-choice card awaiting the gatekeeper, with an
/// `undepend` action bound to `bound_option`.
fn seed_pending_worker_choice_card(fx: &BgCiFixture, bound_option: &str) {
    set_probe_head_sha(fx, OWNER_CI_HEAD_SHA);
    let conn = fx.state.work_db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'failed' WHERE work_item_id = ?1 AND status = 'ready'",
        [&fx.item.id],
    )
    .unwrap();
    let execution_id: String = conn
        .query_row(
            "SELECT execution_id FROM gatekeeper_events WHERE id = 'gk_ci'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let payload = json!({
        "answer_actions": [{
            "answer": bound_option,
            "action": {"kind": "undepend", "dependent": fx.item.id, "prerequisite": fx.item.parent_task_id}
        }]
    });
    conn.execute(
        "INSERT INTO worker_proposals (id, execution_id, work_item_id, kind, payload_json, idempotency_key, created_at)
         VALUES ('prop_choice', ?1, ?2, 'done', ?3, 'choice', strftime('%s', 'now'))",
        params![execution_id, fx.item.id, payload.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status,
         created_at, gatekeeper_event_id, complete_item_on_yes)
         VALUES ('oq_choice', ?1, ?2, 'prop_choice', ?3, 'pending_gatekeeper', strftime('%s', 'now'), 'gk_ci', 0)",
        params![
            fx.item.id,
            execution_id,
            serde_json::to_string(&worker_choice_question()).unwrap()
        ],
    )
    .unwrap();
    conn.execute(
        "UPDATE gatekeeper_events SET trigger_kind = 'operator_question', proposal_id = 'prop_choice', \
         operator_question_id = 'oq_choice' WHERE id = 'gk_ci'",
        [],
    )
    .unwrap();
}

async fn forward_with_ci_rerun(fx: &BgCiFixture) -> Value {
    let question = worker_choice_question();
    fx.send(json!({
        "type": "resolve_gatekeeper_event",
        "event_id": "gk_ci",
        "outcome": placeholder_outcome("Forward the worker card with the re-run bound"),
        "resolution": {
            "outcome": "forward",
            "text": question.text,
            "explanation": question.explanation,
            "retry_ci_on_yes": {
                "pr_url": "mono#42",
                "head_sha": OWNER_CI_HEAD_SHA,
                "job": "buildkite/mono/mac-app-build"
            }
        }
    }))
    .await
}

async fn choose(fx: &BgCiFixture, option: &str) -> Value {
    fx.state.set_bg_coordinator_pid(None);
    fx.send(json!({
        "type": "answer_operator_question",
        "id": "oq_choice",
        "answer": {"kind": "multiple_choice", "value": option}
    }))
    .await
}

fn mac_flake_fixture() -> BgCiFixture {
    BgCiFixture::new(
        DETERMINISTIC_TEST_LOG,
        vec![bk_failure("buildkite/mono/mac-app-build", "job-mac-flake")],
        vec![bk_job("job-mac-flake", "mac-app-build", "empiricist", 1)],
    )
}

#[tokio::test]
async fn forwarded_multiple_choice_card_binds_ci_rerun_to_its_retry_option_and_the_engine_executes_it() {
    let fx = mac_flake_fixture();
    seed_pending_worker_choice_card(&fx, UNDEPEND_OPTION);

    let forwarded = forward_with_ci_rerun(&fx).await;
    assert_eq!(forwarded["type"], "gatekeeper_event", "{forwarded}");
    let card = fx.state.work_db.list_operator_questions(&fx.item.id).unwrap().remove(0);
    assert_eq!(card.status, boss_protocol::OperatorQuestionStatus::Open);
    assert_eq!(
        card.ci_rerun_on_yes.as_ref().map(|spec| spec.head_sha.as_str()),
        Some(OWNER_CI_HEAD_SHA)
    );

    let executions_before = fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len();
    let answered = choose(&fx, RETRY_OPTION).await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");

    assert_eq!(*fx.retried_job_ids.lock().unwrap(), vec!["job-mac-flake"]);
    assert_eq!(
        fx.state.work_db.list_executions(Some(&fx.item.id)).unwrap().len(),
        executions_before,
        "an engine-executed re-run must not dispatch a worker"
    );
    let boss_protocol::WorkItem::Task(item) = fx.state.work_db.get_work_item(&fx.item.id).unwrap() else {
        panic!("expected task/revision");
    };
    assert_eq!(item.status, boss_protocol::TaskStatus::InReview);
    assert_eq!(item.blocked_reason, None);
    assert!(item.description.contains(RETRY_OPTION), "{}", item.description);
}

#[tokio::test]
async fn multiple_choice_ci_rerun_is_refused_when_the_retry_option_has_its_own_action_or_the_flag_is_off() {
    let bound_retry = mac_flake_fixture();
    seed_pending_worker_choice_card(&bound_retry, RETRY_OPTION);
    let refused = forward_with_ci_rerun(&bound_retry).await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "invalid_resolution", "{refused}");

    let off = mac_flake_fixture();
    seed_pending_worker_choice_card(&off, UNDEPEND_OPTION);
    off.state
        .feature_flags
        .set(boss_feature_flags::MULTIPLE_CHOICE_CI_RERUN_FLAG, false)
        .unwrap();
    off.state.work_db.set_multiple_choice_ci_rerun(false).unwrap();
    let refused = forward_with_ci_rerun(&off).await;
    assert_eq!(refused["type"], "gatekeeper_rejected", "{refused}");
    assert_eq!(refused["reason"], "invalid_resolution", "{refused}");

    // A card bound while the flag was on stops calling the provider once it is off.
    let already_bound = mac_flake_fixture();
    seed_pending_worker_choice_card(&already_bound, UNDEPEND_OPTION);
    let forwarded = forward_with_ci_rerun(&already_bound).await;
    assert_eq!(forwarded["type"], "gatekeeper_event", "{forwarded}");
    already_bound.state.work_db.set_multiple_choice_ci_rerun(false).unwrap();
    let answered = choose(&already_bound, RETRY_OPTION).await;
    assert_eq!(answered["type"], "work_item_updated", "{answered}");
    assert_eq!(already_bound.retry_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn owner_retry_choice_counts_as_a_single_use_ci_rerun_approval() {
    let fx = mac_flake_fixture();
    set_probe_head_sha(&fx, OWNER_CI_HEAD_SHA);
    let spec = boss_protocol::CiRerunOnYes {
        pr_url: fx.pr_url.clone(),
        head_sha: OWNER_CI_HEAD_SHA.into(),
        job: "buildkite/mono/mac-app-build".into(),
        reason: None,
    };
    let approval = |chosen: &str| {
        fx.state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO operator_questions (id, work_item_id, execution_id, proposal_id,
                 question_json, status, answer_json, answered_by, answered_at, created_at, gatekeeper_event_id,
                 complete_item_on_yes, ci_rerun_json)
                 VALUES ('oq_choice', ?1, NULL, NULL, ?2, 'answered', ?3, 'human', strftime('%s', 'now'),
                 strftime('%s', 'now'), 'gk_ci', 0, ?4)",
                params![
                    fx.item.id,
                    serde_json::to_string(&worker_choice_question()).unwrap(),
                    serde_json::to_string(&boss_protocol::OperatorAnswer::MultipleChoice { value: chosen.into() })
                        .unwrap(),
                    serde_json::to_string(&spec).unwrap(),
                ],
            )
            .unwrap();
    };
    let retry = json!({
        "type": "retry_ci_job",
        "pr": "mono#42",
        "job": "buildkite/mono/mac-app-build",
        "reason": "Executing the owner's choice"
    });

    approval(PARK_OPTION);
    let parked = fx.send(retry.clone()).await;
    assert_eq!(parked["reason"], "non_infra_failure", "{parked}");

    approval(RETRY_OPTION);
    let retried = fx.send(retry).await;
    assert_eq!(retried["type"], "ci_job_retried", "{retried}");
    assert_eq!(fx.retry_calls.load(Ordering::SeqCst), 1);
}
