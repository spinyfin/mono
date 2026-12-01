use super::*;
use boss_protocol::{CreateExecutionInput, CreateRevisionInput, ExecutionKind, ExecutionStatus};

/// Exercise the RPC and product subscription, including a question on a
/// dependent revision whose retired attempt belongs to the PR's root item.
#[tokio::test]
async fn archive_answer_publishes_ci_clear_for_the_attempt_owner() {
    for ask_on_revision in [false, true] {
        let (state, _dir) = test_server_state_with_fakes();
        let db = &state.work_db;
        let product = boss_work_db::test_support::create_test_product(db).id;
        let owner = boss_work_db::test_support::create_test_chore_manual(db, &product, "PR owner").id;
        let pr = "https://github.com/example/repo/pull/17";
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
                rusqlite::params![owner, pr],
            )
            .unwrap();
        let revision = |description: &str| {
            db.create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&owner)
                    .description(description)
                    .autostart(false)
                    .build(),
                &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
            )
            .unwrap()
            .id
        };
        let fix = revision("Fix failing CI");
        let asked_on = if ask_on_revision {
            revision("Address review")
        } else {
            owner.clone()
        };
        let attempt = db
            .insert_ci_remediation(boss_work_db::CiRemediationInsertInput {
                product_id: product.clone(),
                work_item_id: owner.clone(),
                pr_url: pr.into(),
                pr_number: 17,
                head_branch: "feature".into(),
                head_sha_at_trigger: "mq:head-1".into(),
                attempt_kind: "fix".into(),
                consumes_budget: 1,
                failed_checks: "[]".into(),
                failure_kind: "merge_queue_rebounce".into(),
                before_commit_sha: None,
            })
            .unwrap()
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE ci_remediations SET revision_task_id = ?2 WHERE id = ?1",
                rusqlite::params![attempt.id, fix],
            )
            .unwrap();
        if ask_on_revision {
            assert!(db.gating_prereqs_for(&asked_on).unwrap().contains(&fix));
        }
        let run = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&asked_on)
                    .kind(ExecutionKind::Progression)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.capture_progression_neighbourhood(&run.id).unwrap();
        db.record_progression_episode(&run.id, "ci-question", "S13_revision_chain")
            .unwrap();
        state
            .worker_registry
            .register(std::process::id() as libc::pid_t, run.id.clone());
        submitted(call_with_peer(&state, Some(std::process::id() as libc::pid_t), submit_request(
            &run.id, ProposalKind::RunDone, json!({
                "outcome": "blocked", "summary": "The cancelled fix holds the PR", "criterion": "2",
                "question": {"text": "Skip the cancelled fix?", "answer_type": {"kind": "yes_no"},
                    "explanation": "Context:\nThe fix was cancelled.\nYes:\nThe engine closes it.\nNo:\nIt stays available.\nRecommendation:\nSkip it."},
                "answer_actions": [{"answer": "yes", "action": {"kind": "archive_revision", "revision": fix}}]
            }),
        )).await);
        db.finish_progression_declared(&run.id).unwrap();
        let question = db.list_operator_questions(&asked_on).unwrap().remove(0).question.id;
        let (tx, _rx) = tokio::sync::oneshot::channel::<()>();
        let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
        state.topic_broker.register_session("ci-clear", sink.clone()).await;
        state
            .topic_broker
            .subscribe("ci-clear", &[work_product_topic(&product)])
            .await;

        let reply = answer_question(&state, &question, true).await;
        assert!(matches!(reply, FrontendEvent::WorkItemUpdated { .. }), "{reply:?}");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let FrontendEvent::CiFailureCleared {
                    product_id,
                    work_item_id,
                    pr_url,
                    attempt: row,
                } = sink.next().await.unwrap().payload
                {
                    assert_eq!(product_id, product);
                    assert_eq!(work_item_id, owner);
                    assert_eq!(pr_url, pr);
                    let row = row.expect("clear carries the terminal attempt");
                    assert_eq!(row.id, attempt.id);
                    assert_eq!(row.status, "abandoned");
                    break;
                }
            }
        })
        .await
        .expect("answer publishes the parent's CI clear even when asked on a revision");
    }
}
