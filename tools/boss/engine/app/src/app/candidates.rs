//! Candidate inspection and owner decisions; session authorization is in RequestContract.
use super::*;
use boss_work_db::candidate_decisions::CandidatePlacementChoice;

pub(super) async fn handle(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        session_id,
        peer_pid,
        ..
    } = ctx;
    if let FrontendRequest::ListCandidates { product_id } = req {
        match work_db.list_candidates(&product_id).and_then(|candidates| {
            candidates
                .into_iter()
                .map(|candidate| work_db.candidate_details(candidate))
                .collect()
        }) {
            Ok(candidates) => send_response(
                &sink,
                &request_id,
                FrontendEvent::CandidatesList { product_id, candidates },
            ),
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
        return;
    }
    if !server_state.feature_flags.is_enabled("candidate_decisions") {
        send_work_error(
            &sink,
            &request_id,
            "Candidate decisions are disabled (candidate_decisions is off)",
        );
        return;
    }
    let result = match req {
        FrontendRequest::AcceptCandidate {
            id,
            no_project,
            project_id,
        } => work_db
            .accept_candidate_with_placement(
                &id,
                resolve_status_actor(&server_state, peer_pid),
                server_state
                    .feature_flags
                    .is_enabled("deferred_scope_classified_routing"),
                CandidatePlacementChoice {
                    no_project,
                    project_id: project_id.as_deref(),
                },
            )
            .map(|task| {
                (
                    task.product_id.clone(),
                    vec![task.id.clone()],
                    FrontendEvent::WorkItemCreated {
                        item: boss_work_db::task_to_item(task),
                    },
                )
            }),
        FrontendRequest::RejectCandidate { id, reason } => work_db.reject_candidate(&id, reason).map(|candidate| {
            (
                candidate.candidate.product_id.clone(),
                vec![],
                FrontendEvent::CandidateUpdated { candidate },
            )
        }),
        FrontendRequest::RestoreCandidate { id } => work_db.restore_candidate(&id).map(|candidate| {
            (
                candidate.candidate.product_id.clone(),
                vec![],
                FrontendEvent::CandidateUpdated { candidate },
            )
        }),
        _ => unreachable!(),
    };
    match result {
        Ok((product_id, item_ids, event)) => {
            publish_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "candidate_decided",
                Some(product_id),
                item_ids,
            )
            .await;
            send_response(&sink, &request_id, event);
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::test_server_state;
    use boss_work_db::{CandidateIntake, CandidateIntakeOutcome};

    async fn call(state: &Arc<ServerState>, request: FrontendRequest) -> FrontendEvent {
        let (shutdown, _rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(
            shutdown,
            crate::app::frontend_metrics::test_registry(),
        ));
        handle(
            Dispatch {
                server_state: state.clone(),
                work_db: state.work_db.clone(),
                sink: sink.clone(),
                request_id: "candidate-request".into(),
                session_id: "owner".into(),
                peer_pid: None,
                recv_instant: Instant::now(),
                decode_ms: 0.0,
            },
            request,
        )
        .await;
        sink.next().await.expect("response").payload
    }

    #[tokio::test]
    async fn candidate_requests_keep_owner_control_and_honor_kill_switch() {
        let (state, _dir) = test_server_state();
        state.feature_flags.set("worker_rpc_tier", true).unwrap();
        for request in [
            FrontendRequest::AcceptCandidate {
                id: "cand_one".into(),
                no_project: false,
                project_id: None,
            },
            FrontendRequest::RejectCandidate {
                id: "cand_one".into(),
                reason: None,
            },
            FrontendRequest::RestoreCandidate { id: "cand_one".into() },
        ] {
            for peer in [
                PeerClass::Worker {
                    run_id: "worker".into(),
                },
                PeerClass::BackgroundCoordinator,
                PeerClass::Coordinator,
            ] {
                assert!(
                    state.worker_tier_denial(&peer, &request).is_some(),
                    "{peer:?} {request:?}"
                );
            }
            assert!(state.worker_tier_denial(&PeerClass::Other, &request).is_none());
            state.feature_flags.set("candidate_decisions", false).unwrap();
            assert!(
                matches!(call(&state, request).await, FrontendEvent::WorkError { message } if message.contains("disabled"))
            );
        }
        let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
        assert!(
            state
                .coordinator_denial(
                    &PeerClass::BackgroundCoordinator,
                    Some(1),
                    &FrontendRequest::ListCandidates {
                        product_id: product.id.clone()
                    }
                )
                .is_none()
        );
        assert!(
            matches!(call(&state, FrontendRequest::ListCandidates { product_id: product.id }).await,
            FrontendEvent::CandidatesList { candidates, .. } if candidates.is_empty())
        );
    }

    #[tokio::test]
    async fn candidate_request_lifecycle_returns_backlog_task() {
        let (state, _dir) = test_server_state();
        let product = boss_engine_runtime::test_support::create_test_product(&state.work_db);
        let origin =
            boss_engine_runtime::test_support::create_test_chore_manual(&state.work_db, &product.id, "Inspect parser");
        let outcome = state
            .work_db
            .intake_candidate(
                &CandidateIntake::builder()
                    .source_key("owner-request")
                    .work_item_id(&origin.id)
                    .name("Repair final record")
                    .description("Preserve final record")
                    .rationale("Reproduced lost data")
                    .build(),
            )
            .unwrap();
        let CandidateIntakeOutcome::Created(id) = outcome else {
            panic!("candidate not created")
        };
        assert!(
            matches!(call(&state, FrontendRequest::RejectCandidate { id: id.clone(), reason: None }).await,
            FrontendEvent::CandidateUpdated { candidate } if candidate.candidate.state == "rejected")
        );
        assert!(
            matches!(call(&state, FrontendRequest::RestoreCandidate { id: id.clone() }).await,
            FrontendEvent::CandidateUpdated { candidate } if candidate.candidate.state == "unreviewed")
        );
        let accept = FrontendRequest::AcceptCandidate {
            id,
            no_project: false,
            project_id: None,
        };
        let response = call(&state, accept).await;
        let FrontendEvent::WorkItemCreated {
            item: WorkItem::Chore(task),
        } = response
        else {
            panic!("{response:?}")
        };
        assert!(!task.autostart);
        assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
        assert!(
            matches!(call(&state, FrontendRequest::ListCandidates { product_id: product.id }).await,
            FrontendEvent::CandidatesList { candidates, .. } if candidates[0].candidate.accepted_task_id.as_deref() == Some(task.id.as_str()))
        );
    }
}
