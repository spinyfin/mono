use super::*;
use crate::startup_pane_reconcile::{PanePresence, PanePresenceOracle};
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION;

struct Panes(PanePresence);

#[async_trait::async_trait]
impl PanePresenceOracle for Panes {
    async fn pane_presence(&self, _: &str) -> PanePresence {
        self.0.clone()
    }
}

async fn wait(s: &InterruptedResume, coordinator: &Arc<ExecutionCoordinator>) -> WorkExecution {
    s.db.mark_execution_orphaned(&s.execution.id, "worker lost").unwrap();
    let next = s.successor();
    coordinator.drain_ready_queue_for_test().await;
    let next = s.db.get_execution(&next.id).unwrap();
    assert_eq!(
        next.dispatch_wait_reason.as_deref(),
        Some(DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION)
    );
    assert!(next.dispatch_wait_blocker_id.is_none());
    next
}

async fn starts(
    s: &InterruptedResume,
    next: &WorkExecution,
    coordinator: &Arc<ExecutionCoordinator>,
    runner: &FakeExecutionRunner,
) {
    coordinator.drain_ready_queue_for_test().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !runner.calls.lock().await.iter().any(|(_, id, _, _)| id == &next.id) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(s.db.get_execution(&next.id).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn operator_preserves_orphan_and_successor_restores_work() {
    for already_released in [false, true] {
        let s = InterruptedResume::new().await;
        let runner = Arc::new(FakeExecutionRunner {
            pending: true,
            ..Default::default()
        });
        let coordinator = s.coordinator(runner.clone());
        let next = wait(&s, &coordinator).await;
        if already_released {
            s.cube.active_leases.lock().await.clear();
            s.cube.list_workspaces_response.lock().await.push(
                CubeWorkspaceStatus::builder()
                    .workspace_id("replacement")
                    .workspace_path(s.repo.replacement.clone())
                    .state("free")
                    .lease_generation(1)
                    .build(),
            );
        }
        let message = crate::clear_predecessor::clear(
            &s.db,
            &next,
            coordinator.host_adapter().as_ref(),
            &Panes(PanePresence::Absent),
            &EmptyOccupancy,
            "operator-test",
            false,
        )
        .await
        .unwrap();
        assert!(message.contains(&s.execution.id));
        assert!(message.contains(s.repo.replacement.to_str().unwrap()));
        assert!(message.contains("lease-interrupted"));
        assert!(s.db.preserved_tip(&s.execution.id).unwrap().is_some());
        assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_none());
        assert_eq!(s.cube.release_calls.lock().await.len(), usize::from(!already_released));
        let audit = s.db.list_task_field_audit(&s.execution.work_item_id).unwrap();
        assert!(format!("{audit:?}").contains("operator-test"));
        starts(&s, &next, &coordinator, &runner).await;
        assert_eq!(
            std::fs::read_to_string(s._dir.path().join("next/during-spawn")).unwrap(),
            "keep this too\n"
        );
        assert_eq!(
            std::fs::read_to_string(s._dir.path().join("next/fix")).unwrap(),
            "preserved original work\n"
        );
    }
}

#[tokio::test]
async fn operator_requires_explicit_discard_for_missing_workspace_or_working_copy() {
    for remove_workspace in [false, true] {
        let s = InterruptedResume::new().await;
        let runner = Arc::new(FakeExecutionRunner {
            pending: true,
            ..Default::default()
        });
        let coordinator = s.coordinator(runner.clone());
        let next = wait(&s, &coordinator).await;
        std::fs::remove_dir_all(if remove_workspace {
            s.repo.replacement.clone()
        } else {
            s.repo.replacement.join(".jj")
        })
        .unwrap();
        let adapter = coordinator.host_adapter();
        let error = crate::clear_predecessor::clear(
            &s.db,
            &next,
            adapter.as_ref(),
            &Panes(PanePresence::Absent),
            &EmptyOccupancy,
            "operator-test",
            false,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("--discard-predecessor-work"));
        assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_some());
        assert!(s.cube.release_calls.lock().await.is_empty());
        let message = crate::clear_predecessor::clear(
            &s.db,
            &next,
            adapter.as_ref(),
            &Panes(PanePresence::Absent),
            &EmptyOccupancy,
            "operator-test",
            true,
        )
        .await
        .unwrap();
        assert!(message.contains("explicitly discarded missing"));
        assert!(
            format!("{:?}", s.db.list_task_field_audit(&s.execution.work_item_id).unwrap())
                .contains("explicitly discarded missing")
        );
        starts(&s, &next, &coordinator, &runner).await;
        assert!(!s._dir.path().join("next/during-spawn").exists());
    }
}

#[tokio::test]
async fn operator_refuses_live_and_uncertain_predecessors_even_with_discard() {
    for presence in [
        PanePresence::Present,
        PanePresence::Undetermined {
            reason: "tmux unavailable".into(),
        },
        PanePresence::Absent,
    ] {
        let s = InterruptedResume::new().await;
        let coordinator = s.coordinator(Arc::new(FakeExecutionRunner::default()));
        let next = wait(&s, &coordinator).await;
        if presence == PanePresence::Absent {
            s.db.set_run_shell_pid_for_execution(&s.execution.id, i64::from(std::process::id()))
                .unwrap();
        }
        let error = crate::clear_predecessor::clear(
            &s.db,
            &next,
            coordinator.host_adapter().as_ref(),
            &Panes(presence),
            &EmptyOccupancy,
            "operator-test",
            true,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("live"));
        assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_some());
        assert!(s.db.preserved_tip(&s.execution.id).unwrap().is_none());
        assert!(s.cube.release_calls.lock().await.is_empty());
    }
}

#[tokio::test]
async fn operator_refuses_occupied_workspace() {
    let s = InterruptedResume::new().await;
    let coordinator = s.coordinator(Arc::new(FakeExecutionRunner::default()));
    let next = wait(&s, &coordinator).await;
    let error = crate::clear_predecessor::clear(
        &s.db,
        &next,
        coordinator.host_adapter().as_ref(),
        &Panes(PanePresence::Absent),
        &FixedOccupancy(Occupancy::Occupied),
        "operator-test",
        true,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("occupied"));
    assert!(s.cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn operator_discard_does_not_override_preservation_errors() {
    let s = InterruptedResume::new().await;
    let coordinator = s.coordinator(Arc::new(FakeExecutionRunner::default()));
    let next = wait(&s, &coordinator).await;
    std::fs::write(s.repo.replacement.join(".jj/repo"), "missing-store").unwrap();
    assert!(
        crate::clear_predecessor::clear(
            &s.db,
            &next,
            coordinator.host_adapter().as_ref(),
            &Panes(PanePresence::Absent),
            &EmptyOccupancy,
            "operator-test",
            true
        )
        .await
        .is_err()
    );
    assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_some());
    assert!(s.cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn operator_discard_never_snapshots_or_releases_a_new_holder() {
    let s = InterruptedResume::new().await;
    let coordinator = s.coordinator(Arc::new(FakeExecutionRunner::default()));
    let next = wait(&s, &coordinator).await;
    s.cube.active_leases.lock().await.clear();
    s.cube.active_leases.lock().await.push(
        CubeWorkspaceStatus::builder()
            .workspace_id("replacement")
            .workspace_path(s.repo.replacement.clone())
            .state("leased")
            .lease_id("new-holder")
            .lease_generation(2)
            .build(),
    );
    let error = crate::clear_predecessor::clear(
        &s.db,
        &next,
        coordinator.host_adapter().as_ref(),
        &Panes(PanePresence::Absent),
        &EmptyOccupancy,
        "operator-test",
        true,
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("ownership cannot be confirmed"));
    assert!(s.db.preserved_tip(&s.execution.id).unwrap().is_none());
    assert!(s.db.get_execution(&s.execution.id).unwrap().cube_lease_id.is_some());
    assert!(s.cube.release_calls.lock().await.is_empty());
}

#[tokio::test]
async fn predecessor_validates_stored_blocker_id_when_present() {
    let s = InterruptedResume::new().await;
    let coordinator = s.coordinator(Arc::new(FakeExecutionRunner::default()));
    let next = wait(&s, &coordinator).await;

    s.db.set_dispatch_wait_with_blocker(
        &next.id,
        DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION,
        Some("exec_stale_other"),
    )
    .unwrap();
    let error = crate::clear_predecessor::predecessor(&s.db, &s.execution.work_item_id).unwrap_err();
    assert!(format!("{error:#}").contains("does not match recovery predecessor"));

    s.db.set_dispatch_wait_with_blocker(
        &next.id,
        DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION,
        Some(&s.execution.id),
    )
    .unwrap();
    let (waiting, prior) = crate::clear_predecessor::predecessor(&s.db, &s.execution.work_item_id).unwrap();
    assert_eq!(waiting.id, next.id);
    assert_eq!(prior.id, s.execution.id);
}
