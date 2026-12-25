use super::*;

#[tokio::test]
async fn semantic_ongoing_promotion_respects_closed_efforts_and_primary_unlinks() {
    for removal in [false, true] {
        let server = loopback(|_, _| {
            json!({"action":"promote_ongoing_effort", "confidence":0.95,
                "prior_turn_uids":["a:turn:1","a:turn:2"],
                "new_thread":{"title":"Cache investigation", "status_line":"Tracing"}})
            .to_string()
        })
        .await;
        let (state, _dir) = state_for(&server);
        let product = product(&state);
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product)
                    .name("Cache investigation")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let existing = boss_protocol::CoordinatorThreadSummary::builder()
            .id("original")
            .primary_product_id(&product)
            .title("Cache investigation")
            .primary_project_id(&project.id)
            .creation_trigger(Trigger::OngoingEffort)
            .created_at(BASE_MS)
            .updated_at(BASE_MS)
            .last_activity_at(BASE_MS)
            .build();
        state.work_db.save_coordinator_thread(&existing).unwrap();
        if removal {
            state
                .work_db
                .untag_coordinator_thread_cli(
                    &existing.id,
                    Some(&boss_protocol::CoordinatorThreadLink {
                        target_kind: boss_protocol::CoordinatorThreadLinkKind::Project,
                        target_id: project.id.clone(),
                        product_id: Some(product.clone()),
                    }),
                    None,
                    BASE_MS + MINUTE,
                )
                .unwrap();
        } else {
            let mut closed = existing.clone();
            closed.status = boss_protocol::CoordinatorThreadStatus::Closed;
            closed.closed_at = Some(BASE_MS + MINUTE);
            state.work_db.save_coordinator_thread(&closed).unwrap();
        }
        let before = state.work_db.get_coordinator_thread(&existing.id).unwrap().unwrap();
        for seq in 1..=3 {
            seed_turn(
                &state,
                "a",
                seq,
                &product,
                BASE_MS + seq * 31 * MINUTE,
                "Continue Cache investigation",
                &[format!("project:{}", project.id)],
            );
        }
        run(
            &state,
            Work::from_turns(vec![pending(
                "a:turn:3",
                &product,
                "Continue Cache investigation",
                BASE_MS + 93 * MINUTE,
            )]),
        )
        .await;
        assert_eq!(server.calls(), 1);
        let threads = state
            .work_db
            .list_coordinator_threads(Some(&product), true, None, 10)
            .unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(
            state.work_db.get_coordinator_thread(&existing.id).unwrap().unwrap(),
            before
        );
        assert!(state.work_db.coordinator_turn_threads("a:turn:3").unwrap().is_empty());
    }
}
