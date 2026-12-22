//! Worker prompt: open owner questions on the same PR or chain are listed so a
//! worker can reuse one with `--same-as`.

use super::*;
use boss_protocol::ExecutionKind;
use boss_work_db_test_support::WorkDbFixtures as _;
use tempfile::TempDir;

#[tokio::test]
async fn worker_prompt_lists_sibling_open_questions_but_not_unrelated_prs() {
    let workspace = TempDir::new().unwrap();
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product = crate::test_support::create_test_product(&db);
    let checker = crate::work::FakePrStateChecker::always(crate::work::PrOpenState::Open);
    let mut revisions = Vec::new();
    for (name, pr) in [("Root A", 42), ("Root B", 43)] {
        let root = crate::test_support::create_test_chore_manual(&db, product.id.clone(), name);
        db.update_work_item(
            &root.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(format!("https://github.com/org/repo/pull/{pr}")),
                ..Default::default()
            },
        )
        .unwrap();
        for ask in ["first", "second"] {
            if pr == 43 && ask == "second" {
                continue;
            }
            let revision = db
                .fixture_revision(
                    boss_protocol::CreateRevisionInput::builder()
                        .parent_task_id(&root.id)
                        .description(format!("Fix {ask}"))
                        .build(),
                    &checker,
                )
                .unwrap();
            let execution = db
                .create_execution(
                    crate::work::CreateExecutionInput::builder()
                        .work_item_id(revision.id.clone())
                        .kind(ExecutionKind::RevisionImplementation)
                        .build(),
                )
                .unwrap();
            revisions.push((pr, ask, revision.id, execution));
        }
    }
    let question = boss_protocol::OperatorQuestion {
        text: "Copy sandbox.sh onto the build hosts?".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
        explanation: "Context:\nHosts need the script.\nYes:\nResume.\nNo:\nRevert.".into(),
    };
    let asked = |pr: u32, ask: &str| revisions.iter().find(|r| r.0 == pr && r.1 == ask).unwrap();
    for (pr, ask) in [(42, "first"), (43, "first")] {
        let (_, _, _, execution) = asked(pr, ask);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                [&execution.id],
            )
            .unwrap();
        let payload = serde_json::to_string(&boss_protocol::RunDoneProposalPayload {
            outcome: boss_protocol::RunDoneOutcome::Blocked,
            summary: "Blocked on host setup.".into(),
            question: Some(question.clone()),
            queue_ci_evidence: None,
            superseded_by: None,
        })
        .unwrap();
        db.submit_worker_proposal_with_liveness(
            crate::work::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &execution.work_item_id,
                kind: boss_protocol::ProposalKind::RunDone,
                payload_json: &payload,
                idempotency_key: "ask",
            },
            &|_| false,
        )
        .unwrap()
        .unwrap();
        db.record_worker_awaiting_operator_answer(&execution.id, "blocked", &question)
            .unwrap();
    }
    let sibling_question_id = db
        .list_operator_questions(&asked(42, "first").2)
        .unwrap()
        .remove(0)
        .question
        .id;
    let unrelated_question_id = db
        .list_operator_questions(&asked(43, "first").2)
        .unwrap()
        .remove(0)
        .question
        .id;
    let (_, _, second_id, second_execution) = asked(42, "second");
    let composed = compose_worker_spawn(
        &db,
        "worker-1",
        second_execution,
        &db.get_work_item(second_id).unwrap(),
        workspace.path(),
        None,
        WorkerSpawnOpts::builder().review_signal_checks(|_| &[]).build(),
    )
    .await
    .unwrap();
    assert!(
        composed.prompt_text.contains(&sibling_question_id),
        "{}",
        composed.prompt_text
    );
    assert!(composed.prompt_text.contains("--same-as"));
    assert!(!composed.prompt_text.contains(&unrelated_question_id));
}
