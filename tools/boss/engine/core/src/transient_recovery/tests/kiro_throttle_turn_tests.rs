//! Replays recorded Kiro turns that ended on a structured throttle refusal.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Review-findings worker: "sending requests faster" wording.
const REQUESTS: &str = include_str!(env!("KIRO_THROTTLE_TURN_END_REQUESTS"));
/// Merge-conflict worker: "using credits faster" wording.
const CREDITS: &str = include_str!(env!("KIRO_THROTTLE_TURN_END_CREDITS"));

const FIXTURES: [(&str, &str); 2] = [
    (REQUESTS, "f97c6914-47af-46ec-8560-61dbfda4815f"),
    (CREDITS, "fe1d6ba0-044f-4fc6-973f-6eee6f258411"),
];

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct ThrottleNudger {
    disabled: AtomicBool,
    failure: Option<crate::transient_recovery::ResumeTurnError>,
    legacy_resume: bool,
    throttle_resumes: tokio::sync::Mutex<Vec<String>>,
    /// Pane-refusal resumes and interrupts; a throttled turn needs neither.
    unexpected: AtomicUsize,
    captures: AtomicUsize,
}

#[async_trait]
impl WorkerNudger for ThrottleNudger {
    async fn nudge_worker(&self, _: &str, _: String) -> Result<(), String> {
        Err("throttle recovery must use the throttled-turn resume".into())
    }
    async fn resume_failed_turn_worker(
        &self,
        _: &str,
        _: String,
        _: bool,
    ) -> Result<(), crate::transient_recovery::ResumeTurnError> {
        self.unexpected.fetch_add(1, Ordering::SeqCst);
        Err(crate::transient_recovery::ResumeTurnError::Resumable(
            "throttle recovery must not use the pane-refusal resume".into(),
        ))
    }
    async fn resume_throttled_turn_worker(
        &self,
        id: &str,
        text: String,
    ) -> Result<(), crate::transient_recovery::ResumeTurnError> {
        assert!(text.contains("Continue your unfinished task"));
        self.throttle_resumes.lock().await.push(id.to_owned());
        self.failure.clone().map_or(Ok(()), Err)
    }

    async fn interrupt_credit_worker(&self, _: &str) -> Result<(), String> {
        self.unexpected.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn capture_worker(&self, _: &str) -> Result<String, String> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        Ok("> ask a question or describe a task".into())
    }
    fn verified_kiro_resume_enabled(&self) -> bool {
        !self.legacy_resume
    }
    fn feature_enabled(&self, flag: &str) -> bool {
        assert_eq!(flag, crate::feature_flags::KIRO_THROTTLE_TURN_RECOVERY_FLAG);
        !self.disabled.load(Ordering::SeqCst)
    }
}

fn card_status(f: &Fixture) -> Option<String> {
    f.live
        .snapshot()
        .into_iter()
        .find(|state| state.run_id == f.exec)
        .and_then(|state| state.recovery_status)
}

fn audit(f: &Fixture) -> Vec<String> {
    let work = f.db.get_execution(&f.exec).unwrap().work_item_id;
    f.db.list_task_field_audit(&work)
        .unwrap()
        .into_iter()
        .filter_map(|row| row.detail)
        .collect()
}

/// The fixture with its turn and record ids renamed for a later throttle.
fn throttle_on_turn(fixture: &str, n: usize) -> String {
    fixture.replace("throttled-turn", &format!("throttled-turn-{n}"))
}

#[tokio::test]
async fn both_recorded_throttles_hold_kiro_show_the_wait_and_resume_in_place() {
    for (fixture, request) in FIXTURES {
        let rows: Vec<&str> = fixture.lines().collect();
        let f = Fixture::new(&rows).await;
        let nudger = ThrottleNudger::default();
        assert_eq!(f.pass(&nudger, 0).await.nudged, 0);
        let held = f.db.list_driver_exhaustion().unwrap();
        assert_eq!(held["kiro"].until_epoch_s, f.clock + 300);
        assert!(held["kiro"].provider_message.contains(request));
        let availability = f.db.driver_availability().unwrap();
        assert!(availability.blocked.iter().all(|block| block.driver != "kiro"));
        assert!(
            availability.kiro_concurrency.is_some(),
            "the structured throttle applies the adaptive Kiro cap"
        );
        let waiting = card_status(&f).expect("card shows the provider wait");
        assert_eq!(waiting, "waiting on Kiro rate limit");
        let state = f
            .live
            .snapshot()
            .into_iter()
            .find(|state| state.run_id == f.exec)
            .unwrap();
        assert_eq!(state.recovery_resume_at, Some(f.clock + 300));
        assert!(audit(&f).iter().any(|line| {
            line.contains("Kiro throttled the worker's turn") && line.contains("Adaptive Kiro cap applies")
        }));
        assert!(audit(&f).iter().all(|line| !line.contains("holding Kiro dispatch")));
        assert_eq!(nudger.captures.load(Ordering::SeqCst), 0, "no pane text is needed");

        assert_eq!(f.pass(&nudger, 299).await.nudged, 0);
        assert_eq!(f.pass(&nudger, 300).await.nudged, 1);
        assert_eq!(*nudger.throttle_resumes.lock().await, vec![f.exec.clone()]);
        assert_eq!(nudger.unexpected.load(Ordering::SeqCst), 0, "the turn already ended");
        assert_eq!(
            card_status(&f).as_deref(),
            Some("resuming after Kiro rate limit (attempt 1/3)")
        );
        assert!(audit(&f).iter().any(|line| line.contains("resumed in place (1/3)")));
        assert!(f.reaper.reaped_ids().await.is_empty());
        assert_claim_held(&f.coordinator, &f.exec).await;
        assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);

        // The continuation starts a new native turn: recovered, hold lifted,
        // and the stale refusal never re-arms.
        std::fs::write(
            &f.transcript,
            format!(
                "{fixture}{}\n",
                r#"{"id":"continued","payload":{"type":"turn_start","turnId":"continued"}}"#
            ),
        )
        .unwrap();
        assert_eq!(f.pass(&nudger, 361).await.resumed, 0);
        assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
        assert_eq!(f.pass(&nudger, 900).await.nudged, 0);
        assert_eq!(nudger.throttle_resumes.lock().await.len(), 1);
    }
}

#[tokio::test]
async fn repeated_throttles_escalate_to_bounded_recovery_after_three_resumes() {
    let f = Fixture::new(&[]).await;
    let nudger = ThrottleNudger::default();
    let mut at = 0;
    for n in 0..=3 {
        std::fs::write(&f.transcript, throttle_on_turn(CREDITS, n)).unwrap();
        assert_eq!(f.pass(&nudger, at).await.nudged, 0, "throttle {n} is held first");
        at += 300;
        let outcome = f.pass(&nudger, at).await;
        if n < 3 {
            assert_eq!(outcome.nudged, 1, "throttle {n} resumes in place");
            assert_eq!(outcome.resumed, 0);
        } else {
            assert_eq!(outcome.nudged, 0);
            assert_eq!(outcome.resumed, 1, "the fourth throttle escalates");
        }
        at += 60;
    }
    assert_eq!(nudger.throttle_resumes.lock().await.len(), 3);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    let execution = f.db.get_execution(&f.exec).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Orphaned);
    assert!(audit(&f).iter().any(|line| line.contains("after 3 in-place resumes")));
    assert!(
        audit(&f)
            .iter()
            .any(|line| line.contains("in-place resume budget spent (3/3)") && line.contains("worker will escalate"))
    );
    assert!(audit(&f).iter().all(|line| !line.contains("resume 4/3")));
}

fn throttle_with_hint(n: usize, hint_ms: u64) -> String {
    throttle_on_turn(CREDITS, n).replace(
        r#""retryErrorType":"THROTTLING""#,
        &format!(r#""retryErrorType":"THROTTLING","retryAfterHintMs":{hint_ms}"#),
    )
}

#[tokio::test]
async fn a_long_retry_after_on_the_fourth_throttle_charges_a_transient_retry() {
    let f = Fixture::new(&[]).await;
    let nudger = ThrottleNudger::default();
    let mut at = 0;
    const WAIT: i64 = 3600;
    for n in 0..=3 {
        std::fs::write(&f.transcript, throttle_with_hint(n, 3_600_000)).unwrap();
        assert_eq!(f.pass(&nudger, at).await.nudged, 0, "throttle {n} is held first");
        at += WAIT;
        let outcome = f.pass(&nudger, at).await;
        if n < 3 {
            assert_eq!(outcome.nudged, 1, "throttle {n} resumes in place");
            assert_eq!(outcome.resumed, 0);
        } else {
            assert_eq!(outcome.nudged, 0);
            assert_eq!(outcome.resumed, 1, "the fourth throttle charges a transient retry");
            let escalate_at = f.clock + at;
            let cap_after = f.db.driver_availability().unwrap().kiro_concurrency;
            assert_ne!(
                cap_after.as_ref().map(|cap| cap.last_signal_epoch_s),
                Some(escalate_at),
                "escalation must not observe the Kiro cap a second time"
            );
        }
        at += 60;
    }
    assert_eq!(nudger.throttle_resumes.lock().await.len(), 3);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    let dead = f.db.get_execution(&f.exec).unwrap();
    assert_eq!(dead.status, ExecutionStatus::Orphaned);
    assert_eq!(dead.transient_failure_count, 2);
    let executions = f.db.list_executions(Some(&dead.work_item_id)).unwrap();
    assert!(
        executions
            .iter()
            .any(|execution| execution.status == ExecutionStatus::Ready && execution.transient_failure_count == 3),
        "the fourth throttle must charge the bounded transient budget, not copy the predecessor count"
    );
    assert!(audit(&f).iter().any(|line| line.contains("auto-resuming attempt 3/3")));
    assert!(
        audit(&f)
            .iter()
            .all(|line| !line.contains("Requeued after kiro provider limit"))
    );
}

#[tokio::test]
async fn failed_throttle_resume_keeps_live_worker_without_spending_throttle_budget() {
    let rows: Vec<&str> = REQUESTS.lines().collect();
    let f = Fixture::new(&rows).await;
    let nudger = ThrottleNudger {
        failure: Some(crate::transient_recovery::ResumeTurnError::Resumable(
            "delivery rejected".into(),
        )),
        ..Default::default()
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 300).await.resumed, 0);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_claim_held(&f.coordinator, &f.exec).await;
    let raw =
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .unwrap();
    let recovery: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(recovery["throttle_resumes"], 0);
    assert!(recovery["resume_at"].is_null());
    assert_eq!(recovery["delivery_error"], "delivery rejected");
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn lost_worker_and_legacy_throttle_resume_requeue_on_preserved_work() {
    for legacy_resume in [false, true] {
        let rows: Vec<&str> = REQUESTS.lines().collect();
        let f = Fixture::new(&rows).await;
        let nudger = ThrottleNudger {
            failure: Some(if legacy_resume {
                crate::transient_recovery::ResumeTurnError::Resumable("delivery rejected".into())
            } else {
                crate::transient_recovery::ResumeTurnError::WorkerLost("worker gone".into())
            }),
            legacy_resume,
            ..Default::default()
        };
        f.pass(&nudger, 0).await;
        assert_eq!(f.pass(&nudger, 300).await.resumed, 1);
        assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
        assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Orphaned);
    }
}

#[tokio::test]
async fn kill_switch_off_ignores_the_structured_throttle() {
    let rows: Vec<&str> = REQUESTS.lines().collect();
    let f = Fixture::new(&rows).await;
    let nudger = ThrottleNudger {
        disabled: AtomicBool::new(true),
        ..Default::default()
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 300).await.nudged, 0);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    assert!(card_status(&f).is_none());
    assert!(nudger.throttle_resumes.lock().await.is_empty());
}

#[tokio::test]
async fn turning_the_kill_switch_off_drops_a_pending_throttle_resume() {
    let rows: Vec<&str> = REQUESTS.lines().collect();
    let f = Fixture::new(&rows).await;
    let nudger = ThrottleNudger::default();
    assert_eq!(f.pass(&nudger, 0).await.nudged, 0);
    assert!(card_status(&f).is_some());
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_some()
    );
    nudger.disabled.store(true, Ordering::SeqCst);
    assert_eq!(f.pass(&nudger, 299).await.nudged, 0);
    assert!(nudger.throttle_resumes.lock().await.is_empty());
    assert!(card_status(&f).is_none());
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_none()
    );
    assert_eq!(f.pass(&nudger, 300).await.nudged, 0);
    assert!(nudger.throttle_resumes.lock().await.is_empty());
    assert!(
        audit(&f)
            .iter()
            .any(|line| line.contains("throttle-turn recovery disabled"))
    );
}
