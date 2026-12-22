use super::*;
use boss_work_db::WorkDbTestCreators;

async fn raise_close_card(state: &Arc<ServerState>, item: &Task) -> Value {
    request(
        state,
        resolution(json!({
            "outcome": "raise_card", "on_item": item.id, "complete_item_on_yes": true,
            "question": {
                "text": "Close this item because the work is already complete?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nThe work has already shipped.\nYes:\nThe item closes without another worker.\nNo:\nA worker resumes to investigate remaining work.\nRecommendation:\nChoose Yes because nothing remains."
            }
        })),
    )
    .await
}

#[tokio::test]
async fn owner_yes_closes_previously_run_chore_without_another_execution() {
    let (state, _dir, item) = fixture();
    let before = state.work_db.list_executions(Some(&item.id)).unwrap();
    assert!(!before.is_empty(), "reproduce a previously run item");
    let reply = raise_close_card(&state, &item).await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let cards = state.work_db.list_operator_questions(&item.id).unwrap();
    let outcome = state
        .work_db
        .answer_operator_question(
            &cards[0].question.id,
            boss_protocol::OperatorAnswer::YesNo { value: true },
        )
        .unwrap();
    assert!(!outcome.minted_execution);
    let WorkItem::Chore(closed) = outcome.item else {
        panic!("expected chore")
    };
    assert_eq!(closed.status, boss_protocol::TaskStatus::Done);
    assert!(!closed.autostart);
    assert!(closed.completed_at.is_some());
    assert!(closed.description.contains(&cards[0].question.text));
    assert_eq!(closed.last_status_actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    let after = state.work_db.list_executions(Some(&item.id)).unwrap();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert_eq!(
        state.work_db.list_operator_questions(&item.id).unwrap()[0].status,
        boss_protocol::OperatorQuestionStatus::Answered
    );
}

#[tokio::test]
async fn owner_no_on_close_card_resumes_instead_of_closing() {
    let (state, _dir, item) = fixture();
    let reply = raise_close_card(&state, &item).await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let cards = state.work_db.list_operator_questions(&item.id).unwrap();
    let outcome = state
        .work_db
        .answer_operator_question(
            &cards[0].question.id,
            boss_protocol::OperatorAnswer::YesNo { value: false },
        )
        .unwrap();
    let WorkItem::Chore(resumed) = outcome.item else {
        panic!("expected chore")
    };
    assert!(!resumed.status.is_terminal());
    assert!(outcome.minted_execution);
}

#[tokio::test]
async fn close_cards_refuse_unfinished_runs_and_owned_prs_at_creation_and_answer() {
    for at_answer in [false, true] {
        for problem in ["running", "ready", "pr"] {
            let (state, _dir, item) = fixture();
            let card_id = if at_answer {
                let reply = raise_close_card(&state, &item).await;
                assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
                Some(
                    state.work_db.list_operator_questions(&item.id).unwrap()[0]
                        .question
                        .id
                        .clone(),
                )
            } else {
                None
            };
            let conn = state.work_db.connect().unwrap();
            if problem == "pr" {
                conn.execute(
                    "UPDATE tasks SET pr_url = 'https://github.com/acme/repo/pull/12' WHERE id = ?1",
                    [&item.id],
                )
                .unwrap();
            } else {
                conn.execute(
                    "UPDATE work_executions SET status = ?2 WHERE work_item_id = ?1",
                    params![item.id, problem],
                )
                .unwrap();
            }
            drop(conn);
            let before = snapshot(&state);
            if let Some(card) = card_id {
                assert!(
                    state
                        .work_db
                        .answer_operator_question(&card, boss_protocol::OperatorAnswer::YesNo { value: true })
                        .is_err()
                );
            } else {
                let reply = raise_close_card(&state, &item).await;
                assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
            }
            assert_eq!(snapshot(&state), before, "{problem}, at_answer={at_answer}");
        }
    }
}

#[tokio::test]
async fn coordinator_cannot_answer_its_own_close_card() {
    let (state, _dir, item) = fixture();
    let reply = raise_close_card(&state, &item).await;
    assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
    let cards = state.work_db.list_operator_questions(&item.id).unwrap();
    let before = snapshot(&state);
    let result = state.work_db.answer_operator_question_from(
        &cards[0].question.id,
        boss_protocol::OperatorAnswer::YesNo { value: true },
        &boss_work_db::StaticPrStateChecker(boss_work_db::PrOpenState::Open),
        "boss",
        None,
        false,
    );
    assert!(result.is_err());
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn deferred_scope_followup_with_origin_pr_closes_without_another_execution() {
    for in_project in [false, true] {
        let (state, _dir, source) = fixture();
        let db = &state.work_db;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/4687' WHERE id = ?1",
                [&source.id],
            )
            .unwrap();
        let execution = db.list_executions(Some(&source.id)).unwrap().remove(0);
        let attention = db
            .create_attention_item(boss_work_db::CreateAttentionItemInput {
                execution_id: Some(execution.id),
                work_item_id: None,
                kind: "deferred_scope".into(),
                status: None,
                title: "Remaining cleanup".into(),
                body_markdown: "[deferred-scope] summary=\"Remaining cleanup\" reason=\"Separate cleanup\"".into(),
                resolved_at: None,
            })
            .unwrap();
        let (_, item) = db.create_task_from_deferred_scope_attention(&attention.id).unwrap();
        assert_eq!(item.kind, boss_protocol::TaskKind::Followup);
        assert_eq!(item.origin_pr_number, Some(4687));
        assert!(item.pr_url.is_none());
        if in_project {
            let project = db
                .create_project(
                    boss_protocol::CreateProjectInput::builder()
                        .product_id(&item.product_id)
                        .name("Project cleanup")
                        .no_design_task(true)
                        .build(),
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET project_id = ?2 WHERE id = ?1",
                    params![item.id, project.id],
                )
                .unwrap();
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE gatekeeper_events SET work_item_id = ?1, task_snapshot_updated_at = ?2,
             task_description_sha256 = ?3 WHERE id = 'gk_test'",
                params![
                    item.id,
                    item.updated_at,
                    boss_work_db::gatekeeper::task_description_sha256(&item.description)
                ],
            )
            .unwrap();
        let before = db.list_executions(Some(&item.id)).unwrap();
        assert!(before.is_empty());
        let reply = raise_close_card(&state, &item).await;
        if in_project {
            assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
            assert!(db.list_operator_questions(&item.id).unwrap().is_empty());
        } else {
            assert_eq!(reply["type"], "gatekeeper_event", "{reply}");
            let cards = db.list_operator_questions(&item.id).unwrap();
            let outcome = db
                .answer_operator_question(
                    &cards[0].question.id,
                    boss_protocol::OperatorAnswer::YesNo { value: true },
                )
                .unwrap();
            assert!(!outcome.minted_execution);
            let WorkItem::Chore(closed) = outcome.item else {
                panic!("expected chore-side followup")
            };
            assert_eq!(closed.status, boss_protocol::TaskStatus::Done);
            assert!(closed.completed_at.is_some());
        }
        assert_eq!(
            serde_json::to_value(db.list_executions(Some(&item.id)).unwrap()).unwrap(),
            serde_json::to_value(before).unwrap(),
        );
    }
}
