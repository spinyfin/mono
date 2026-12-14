use super::*;

/// Expected recovery-pass outcome for a live slot whose transcript ends on a
/// transient API error. Exhaustive over [`WorkerActivity::ALL`].
#[derive(Debug, PartialEq, Eq)]
enum ActivityRecovery {
    LeftUntouched,
    Nudged,
    NonNudge,
}

#[tokio::test]
async fn recovery_inspects_idle_transcripts_but_leaves_starting_and_working_workers_alone() {
    for activity in WorkerActivity::ALL {
        let expected = match activity {
            WorkerActivity::Spawning | WorkerActivity::Working => ActivityRecovery::LeftUntouched,
            WorkerActivity::Idle
            | WorkerActivity::WaitingForInput
            | WorkerActivity::WaitingOnWork
            | WorkerActivity::WaitOverdue => ActivityRecovery::Nudged,
            WorkerActivity::Errored | WorkerActivity::Terminated => ActivityRecovery::NonNudge,
        };
        let (dir, db) = open_db();
        let product_id = create_product(&db);
        let work_item_id = create_active_chore(&db, &product_id, "test chore");
        let transcript = write_transcript(&dir, "t.jsonl", &[NORMAL_LINE, SOCKET_ERROR_LINE]);
        let db = Arc::new(db);
        let exec_id = create_running_execution(&db, &work_item_id, &transcript, 0);
        let live = Arc::new(LiveWorkerStateRegistry::new());
        let coordinator = make_coordinator(db.clone(), 2);
        let worker_id = coordinator.worker_pool().claim_worker(&exec_id, None).await.unwrap();
        let slot_id = boss_execution_contracts::slot_id_from_worker_id(&worker_id).unwrap();
        register_idle_slot(&live, slot_id, &exec_id, &work_item_id);
        live.set_activity_for_test(slot_id, *activity);
        let nudger = RecordingNudger::new();
        let mut nudged = HashSet::new();
        let (outcome, sink, reaped) = run_pass(&db, &live, &coordinator, &nudger, &mut nudged).await;
        match expected {
            ActivityRecovery::LeftUntouched => {
                assert_eq!(outcome, TransientRecoveryOutcome::default(), "{activity:?}");
                assert!(reaped.is_empty(), "{activity:?}");
                assert!(!nudged.contains(&exec_id), "{activity:?}");
                assert_eq!(nudger.nudged_ids().await.len(), 0, "{activity:?}");
                assert_eq!(sink.events().await.len(), 0, "{activity:?}");
                assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
                assert_eq!(live.get(slot_id).unwrap().activity, *activity);
                assert!(live.get(slot_id).unwrap().recovery_status.is_none());
            }
            ActivityRecovery::Nudged => {
                assert_eq!(outcome.nudged, 1, "{activity:?}");
                assert_eq!((outcome.resumed, outcome.escalated), (0, 0), "{activity:?}");
                assert!(reaped.is_empty(), "{activity:?}");
                assert!(nudged.contains(&exec_id), "{activity:?}");
                assert_eq!(nudger.nudged_ids().await.len(), 1, "{activity:?}");
                assert_eq!(sink.events().await.len(), 1, "{activity:?}");
                assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Running);
                assert!(live.get(slot_id).unwrap().recovery_status.is_some());
            }
            ActivityRecovery::NonNudge => {
                assert_eq!(outcome.nudged, 0, "{activity:?}");
                assert_eq!(outcome.resumed, 1, "{activity:?}");
                assert_eq!(outcome.escalated, 0, "{activity:?}");
                assert_eq!(reaped, vec![exec_id.clone()], "{activity:?}");
                assert_eq!(nudger.nudged_ids().await.len(), 0, "{activity:?}");
                assert_eq!(db.get_execution(&exec_id).unwrap().status, ExecutionStatus::Orphaned);
            }
        }
    }
}
