use super::*;

#[tokio::test]
async fn silent_resume_cancellation_without_progress_requeues_after_grace() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = KiroNudger {
        pane: "Kiro is working".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3600).await.nudged, 1);
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new().append(true).open(&f.transcript).unwrap(),
        r#"{{"id":"cancelled","payload":{{"type":"turn_end","turnId":"silent-turn","stopReason":"cancelled"}}}}"#
    )
    .unwrap();
    assert_eq!(f.pass(&nudger, 3659).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 3660).await.resumed, 1);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
}

#[tokio::test]
async fn silent_resume_with_native_progress_recovers() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = KiroNudger {
        pane: "Kiro is working".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3600).await.nudged, 1);
    std::fs::write(&f.transcript, concat!(
        "{\"id\":\"cancelled\",\"payload\":{\"type\":\"turn_end\",\"turnId\":\"silent-turn\",\"stopReason\":\"cancelled\"}}\n",
        "{\"id\":\"continued\",\"payload\":{\"type\":\"turn_start\",\"turnId\":\"continued\"}}\n"
    )).unwrap();
    assert_eq!(f.pass(&nudger, 3660).await.resumed, 0);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
}

#[tokio::test]
async fn renewed_silent_failures_rearm_without_transcript_progress() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = KiroNudger {
        pane: "Kiro is working".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 3600).await.nudged, 0);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    f.pass(&nudger, 3900).await;
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 7500
    );
}
