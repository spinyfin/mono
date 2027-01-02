use super::*;
use crate::driver::kiro::credit_rate_limit::MESSAGE;

#[path = "provider_stall_move_tests.rs"]
mod provider_stall_move_tests;

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct KiroNudger {
    pane: String,
    fail: bool,
    verified: bool,
    nudged: tokio::sync::Mutex<Vec<String>>,
    captures: std::sync::atomic::AtomicUsize,
    interrupts: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl WorkerNudger for KiroNudger {
    fn verified_kiro_resume_enabled(&self) -> bool {
        self.verified
    }
    async fn capture_worker(&self, _: &str) -> Result<String, String> {
        self.captures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.pane.clone())
    }
    async fn nudge_worker(&self, id: &str, _: String) -> Result<(), String> {
        self.nudged.lock().await.push(id.to_owned());
        if self.fail {
            Err("delivery rejected".into())
        } else {
            Ok(())
        }
    }

    async fn interrupt_credit_worker(&self, _: &str) -> Result<(), String> {
        self.interrupts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

fn refusal_pane() -> String {
    format!(
        "• {MESSAGE} (Request ID: example-request)\n▸ Credits: turn 16.92 • session 16.92 | Time: 55m 45s\n> ask a question or describe a task"
    )
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _dir: TempDir,
    db: Arc<WorkDb>,
    live: LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    exec: String,
    transcript: String,
    reaper: RecordingReaper,
    clock: i64,
    throttle: std::sync::Mutex<crate::transient_recovery::CreditRecoveryThrottle>,
    cube: RecordingCube,
}

impl Fixture {
    async fn new(rows: &[&str]) -> Self {
        let (dir, db) = open_db();
        let product = create_product(&db);
        db.update_work_item(
            &product,
            crate::work::WorkItemPatch {
                default_driver: Some("kiro".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let work = create_active_chore(&db, &product, "credit rate recovery");
        let transcript = write_transcript(&dir, "kiro.jsonl", rows);
        let db = Arc::new(db);
        let exec = create_running_execution(&db, &work, &transcript, 2);
        let live = LiveWorkerStateRegistry::new();
        let coordinator = make_coordinator(db.clone(), 2);
        let worker = coordinator.worker_pool().claim_worker(&exec, None).await.unwrap();
        let slot = boss_execution_contracts::slot_id_from_worker_id(&worker).unwrap();
        register_idle_slot(&live, slot, &exec, &work);
        Self {
            _dir: dir,
            db,
            live,
            coordinator,
            exec,
            transcript,
            reaper: RecordingReaper::new(),
            clock: now(),
            throttle: Default::default(),
            cube: Default::default(),
        }
    }

    async fn pass(&self, nudger: &dyn WorkerNudger, seconds: i64) -> TransientRecoveryOutcome {
        let sink = RecordingDispatchEventSink::new();
        let cx = RecoveryContext {
            work_db: &self.db,
            live_states: &self.live,
            coordinator: self.coordinator.clone(),
            dispatch_events: &sink,
            policy: &RecoveryPolicy::default(),
            nudger,
            reaper: &self.reaper,
            cube_client: &self.cube,
            host_adapters: &StubHosts(None),
            throttle: &self.throttle,
        };
        // A fresh in-memory set each time also exercises engine-restart recovery.
        run_one_pass(&cx, &mut HashSet::new(), self.clock + seconds).await
    }

    fn nudger(&self, fail: bool) -> KiroNudger {
        KiroNudger {
            pane: refusal_pane(),
            fail,
            verified: true,
            nudged: Default::default(),
            captures: Default::default(),
            interrupts: Default::default(),
        }
    }
}

#[tokio::test]
async fn pane_refusal_holds_dispatch_then_resumes_the_same_worker() {
    let f = Fixture::new(&[]).await;
    let nudger = f.nudger(false);
    assert_eq!(f.pass(&nudger, 0).await.nudged, 0);
    let held = f.db.list_driver_exhaustion().unwrap();
    assert_eq!(held["kiro"].until_epoch_s, f.clock + 300);
    assert!(held["kiro"].provider_message.contains("example-request"));
    let availability = f.db.driver_availability().unwrap();
    assert!(availability.blocked.iter().all(|block| block.driver != "kiro"));
    assert!(
        availability
            .exclusions
            .iter()
            .all(|line| !line.starts_with("kiro excluded: quota"))
    );
    let cap = availability
        .kiro_concurrency
        .expect("credit-rate applies the adaptive cap");
    assert_eq!(cap.limit, 1);
    assert_eq!(cap.last_signal, format!("{MESSAGE} (Request ID: example-request)"));
    assert_eq!(f.pass(&nudger, 299).await.nudged, 0);
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 300
    );
    assert_eq!(f.pass(&nudger, 300).await.nudged, 1);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_claim_held(&f.coordinator, &f.exec).await;
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
    // Native turn_start proves the same session admitted a new turn, so it
    // does not kill the resumed worker when no other provider can take it.
    // A bare turn_start does not clear the waiting state of the stall record.
    std::fs::write(
        &f.transcript,
        r#"{"id":"next-turn","payload":{"type":"turn_start","turnId":"next"}}"#,
    )
    .unwrap();
    assert_eq!(f.pass(&nudger, 360).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 900).await.nudged, 0);
    assert_eq!(*nudger.nudged.lock().await, vec![f.exec.clone()]);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert!(
        f.db.provider_stall(&f.exec).unwrap().unwrap().waiting,
        "a bare turn_start must not clear the waiting state of a pane-only stall"
    );
}

struct ResumeError {
    inner: KiroNudger,
    error: ResumeTurnError,
}

#[async_trait]
impl WorkerNudger for ResumeError {
    fn verified_kiro_resume_enabled(&self) -> bool {
        self.inner.verified
    }
    async fn capture_worker(&self, id: &str) -> Result<String, String> {
        self.inner.capture_worker(id).await
    }
    async fn nudge_worker(&self, _: &str, _: String) -> Result<(), String> {
        Err(self.error.message().to_owned())
    }
    async fn resume_failed_turn_worker(&self, _: &str, _: String, _: bool) -> Result<(), ResumeTurnError> {
        Err(self.error.clone())
    }
    async fn interrupt_credit_worker(&self, id: &str) -> Result<(), String> {
        self.inner.interrupt_credit_worker(id).await
    }
}

#[tokio::test]
async fn owner_draft_keeps_the_worker_then_escalates_without_requeue() {
    let f = Fixture::new(&[]).await;
    let nudger = ResumeError {
        inner: KiroNudger {
            pane: "> try again".into(),
            ..f.nudger(false)
        },
        error: ResumeTurnError::Resumable("Kiro composer is not empty and idle; no retry text written".into()),
    };
    f.pass(&f.nudger(false), 0).await;
    assert_eq!(f.pass(&nudger, 300).await.resumed, 0);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
    assert_eq!(f.pass(&nudger, 330).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 450).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 750).await.resumed, 0);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
    assert_claim_held(&f.coordinator, &f.exec).await;
    let attention =
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_CREDIT_RECOVERY_ATTENTION_KIND,
        )
        .unwrap();
    assert_eq!(attention.len(), 1);
    assert!(
        attention[0]
            .body_markdown
            .contains("same worker and workspace are preserved")
    );
    // Turning the kill switch off restores requeue even after credit retries
    // were exhausted and escalated.
    let flag_off = ResumeError {
        inner: KiroNudger {
            verified: false,
            ..f.nudger(false)
        },
        error: ResumeTurnError::Resumable("Kiro composer is not empty and idle; no retry text written".into()),
    };
    assert_eq!(f.pass(&flag_off, 750).await.resumed, 1);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Orphaned);
}

#[tokio::test]
async fn flag_off_failed_credit_resume_requeues_without_retry_budget_charge() {
    let f = Fixture::new(&[]).await;
    let nudger = KiroNudger {
        verified: false,
        ..f.nudger(true)
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 300).await.resumed, 1);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    let execution = f.db.get_execution(&f.exec).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Orphaned);
    assert_eq!(execution.transient_failure_count, 2);
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 600
    );
}

#[tokio::test]
async fn lost_worker_on_credit_resume_still_requeues() {
    let f = Fixture::new(&[]).await;
    let loss = ResumeError {
        inner: f.nudger(false),
        error: ResumeTurnError::WorkerLost("no worker pane mapped for that run id".into()),
    };
    f.pass(&loss, 0).await;
    assert_eq!(f.pass(&loss, 300).await.resumed, 1);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    let execution = f.db.get_execution(&f.exec).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Orphaned);
}

#[tokio::test]
async fn accepted_delivery_without_native_progress_is_requeued() {
    let f = Fixture::new(&[]).await;
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 300).await.nudged, 1);
    assert_eq!(f.pass(&nudger, 359).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 360).await.resumed, 1);
    assert_eq!(*nudger.nudged.lock().await, vec![f.exec.clone()]);
}

#[tokio::test]
async fn ordinary_idle_does_not_hold_or_resume() {
    let f = Fixture::new(&[NORMAL_LINE]).await;
    let nudger = KiroNudger {
        pane: "> ask a question or describe a task".into(),
        fail: false,
        verified: true,
        nudged: Default::default(),
        captures: Default::default(),
        interrupts: Default::default(),
    };
    let result = f.pass(&nudger, 0).await;
    assert_eq!(result.nudged, 0);
    assert_eq!(result.resumed, 0);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    assert!(f.reaper.reaped_ids().await.is_empty());
}

#[tokio::test]
async fn native_error_is_preferred_and_needs_no_pane_text() {
    let row = serde_json::json!({"id": "error-1", "payload": {"type": "error", "message": MESSAGE}}).to_string();
    let f = Fixture::new(&[&row]).await;
    let nudger = KiroNudger {
        pane: String::new(),
        fail: false,
        verified: true,
        nudged: Default::default(),
        captures: Default::default(),
        interrupts: Default::default(),
    };
    f.pass(&nudger, 0).await;
    assert_eq!(f.db.list_driver_exhaustion().unwrap()["kiro"].provider_message, MESSAGE);
    assert_eq!(f.pass(&nudger, 300).await.nudged, 1);
}

#[tokio::test]
async fn pane_refusal_is_detected_when_native_stop_was_missing() {
    let f = Fixture::new(&[]).await;
    let state = f.live.snapshot().into_iter().find(|s| s.run_id == f.exec).unwrap();
    f.live.apply_event(
        state.slot_id,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "work".into(),
        },
    );
    f.pass(&f.nudger(false), 0).await;
    assert!(f.db.list_driver_exhaustion().unwrap().contains_key("kiro"));
}

#[tokio::test]
async fn native_progress_does_not_rediscover_the_same_error_from_pane_history() {
    let evidence = format!("{MESSAGE} (Request ID: example-request)");
    let row = serde_json::json!({"id": "error-1", "payload": {"type": "error", "message": evidence}}).to_string();
    let f = Fixture::new(&[&row]).await;
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 300).await;
    std::fs::write(
        &f.transcript,
        format!("{row}\n{{\"id\":\"resumed\",\"payload\":{{\"type\":\"turn_start\",\"turnId\":\"next\"}}}}\n"),
    )
    .unwrap();
    assert_eq!(f.pass(&nudger, 360).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 900).await.resumed, 0);
    assert_eq!(nudger.nudged.lock().await.len(), 1);
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_native_refusal_with_the_same_message_starts_a_new_backoff() {
    let row = serde_json::json!({"id": "error-1", "payload": {"type": "error", "message": MESSAGE}}).to_string();
    let f = Fixture::new(&[&row]).await;
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 300).await;
    let next = serde_json::json!({"id": "error-2", "payload": {"type": "error", "message": MESSAGE}}).to_string();
    std::fs::write(&f.transcript, next).unwrap();
    assert_eq!(f.pass(&nudger, 360).await.resumed, 0);
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 660
    );
    assert_eq!(f.pass(&nudger, 659).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 660).await.nudged, 1);
}

#[tokio::test]
async fn corrupt_state_is_discarded_and_recovery_can_resume() {
    let f = Fixture::new(&[]).await;
    let key = format!("kiro_credit_recovery.{}", f.exec);
    f.db.set_metadata(&key, "{broken").unwrap();
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    assert_eq!(f.pass(&nudger, 300).await.nudged, 1);
    assert!(serde_json::from_str::<serde_json::Value>(&f.db.get_metadata(&key).unwrap().unwrap()).is_ok());
}

#[tokio::test]
async fn requeue_retries_do_not_extend_the_refusal_hold_and_clean_up_after_reap() {
    let mut f = Fixture::new(&[]).await;
    f.reaper = RecordingReaper::reporting(PaneReleaseOutcome::NoLiveWorker);
    let nudger = ResumeError {
        inner: f.nudger(false),
        error: ResumeTurnError::WorkerLost("no worker pane mapped for that run id".into()),
    };
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 300).await;
    f.pass(&nudger, 400).await;
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 600
    );
    f.reaper = RecordingReaper::new();
    assert_eq!(f.pass(&nudger, 500).await.resumed, 1);
    assert!(
        f.db.get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn native_credit_spelling_and_provider_backoff_determine_retry_time() {
    let message = "credit_consumption_rate_exceeded retryAfterHintMs: 900000";
    let row = serde_json::json!({"id":"provider-refusal", "payload":{"type":"error", "message":message}}).to_string();
    let f = Fixture::new(&[&row]).await;
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 900
    );
    assert_eq!(f.pass(&nudger, 899).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 900).await.nudged, 1);
}

#[tokio::test]
async fn working_non_kiro_retains_early_return_and_grace_accounting() {
    let f = Fixture::new(&[]).await;
    let execution = f.db.get_execution(&f.exec).unwrap();
    f.db.update_work_item(
        &execution.work_item_id,
        crate::work::WorkItemPatch {
            driver: Some("claude".into()),
            ..Default::default()
        },
    )
    .unwrap();
    f.db.force_started_at_for_test(&f.exec, f.clock).unwrap();
    let state = f.live.snapshot().into_iter().next().unwrap();
    f.live.apply_event(
        state.slot_id,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "work".into(),
        },
    );
    assert_eq!(f.pass(&f.nudger(false), 0).await.grace_skipped, 0);
}

#[tokio::test]
async fn working_pane_capture_is_throttled_between_sweeps() {
    let f = Fixture::new(&[]).await;
    let state = f.live.snapshot().into_iter().next().unwrap();
    f.live.apply_event(
        state.slot_id,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "work".into(),
        },
    );
    let nudger = KiroNudger {
        pane: "Kiro is working · 32m".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 1).await;
    assert_eq!(nudger.captures.load(std::sync::atomic::Ordering::SeqCst), 1);
    f.pass(&nudger, 60).await;
    assert_eq!(nudger.captures.load(std::sync::atomic::Ordering::SeqCst), 1);
    f.pass(&nudger, 300).await;
    assert_eq!(nudger.captures.load(std::sync::atomic::Ordering::SeqCst), 2);
}

fn silent_retry_log(home: &std::path::Path, rows: &str) -> std::path::PathBuf {
    let log_dir = home.join("logs/20261211T000000-1");
    std::fs::create_dir_all(&log_dir).unwrap();
    let log = log_dir.join("kiro.log");
    std::fs::write(&log, rows).unwrap();
    log
}

fn silent_retry_rows(at: &str) -> String {
    let error = serde_json::json!({
        "turnId": "silent-turn",
        "timestamp": at,
        "message": r#"q.create_response.http_error {"statusCode":429,"reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED"}"#
    });
    let hint = serde_json::json!({
        "turnId": "silent-turn",
        "timestamp": at,
        "message": r#"q-client-retry.retry-after-hint.applied {"rawHintMs":3600000}"#
    });
    format!("{error}\n{error}\n{hint}\n")
}

async fn silent_working_fixture() -> Fixture {
    let row =
        r#"{"id":"open","payload":{"type":"turn_start","turnId":"silent-turn","timestamp":"2026-12-11T09:00:00Z"}}"#;
    let f = Fixture::new(&[row]).await;
    let state = f.live.snapshot().into_iter().next().unwrap();
    f.live.apply_event(
        state.slot_id,
        &WorkerEvent::UserPromptSubmit {
            session_id: "s".into(),
            prompt: "work".into(),
        },
    );
    f
}

#[tokio::test]
async fn silent_structured_retry_loop_holds_working_kiro_then_resumes_in_place() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let one = serde_json::json!({
        "turnId": "silent-turn",
        "timestamp": "2026-12-11T09:14:52Z",
        "message": r#"q.create_response.http_error {"statusCode":429,"reason":"CREDIT_CONSUMPTION_RATE_EXCEEDED"}"#
    })
    .to_string();
    let log = silent_retry_log(&home, &format!("{one}\n"));
    let nudger = KiroNudger {
        pane: "Kiro is working · 32m".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:14:52Z")).unwrap();
    f.pass(&nudger, 60).await;
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
    f.pass(&nudger, 300).await;
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 3900
    );
    f.pass(&nudger, 3600).await;
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 3900
    );
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3900).await.nudged, 1);
    assert_eq!(nudger.interrupts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn silent_retry_loop_requeues_when_in_place_resume_fails() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = ResumeError {
        inner: KiroNudger {
            pane: "Kiro is working · 32m".into(),
            ..f.nudger(false)
        },
        error: ResumeTurnError::WorkerLost("no worker pane mapped for that run id".into()),
    };
    f.pass(&nudger, 300).await;
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3900).await.resumed, 1);
    assert_eq!(f.reaper.reaped_ids().await, vec![f.exec.clone()]);
    assert_eq!(f.db.get_execution(&f.exec).unwrap().transient_failure_count, 2);
}

#[tokio::test]
async fn silent_retry_loop_retries_then_escalates_when_resumable_delivery_fails_after_interrupt() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = ResumeError {
        inner: KiroNudger {
            pane: "Kiro is working · 32m".into(),
            ..f.nudger(false)
        },
        error: ResumeTurnError::Resumable("Kiro composer is not empty and idle; no retry text written".into()),
    };
    f.pass(&nudger, 300).await;
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:20:00Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3900).await.resumed, 0);
    assert_eq!(nudger.inner.interrupts.load(std::sync::atomic::Ordering::SeqCst), 1);
    std::fs::write(
        &f.transcript,
        concat!(
            r#"{"id":"open","payload":{"type":"turn_start","turnId":"silent-turn","timestamp":"2026-12-11T09:00:00Z"}}"#,
            "\n",
            r#"{"id":"end","payload":{"type":"turn_end","turnId":"silent-turn","timestamp":"2026-12-11T10:05:00Z"}}"#,
            "\n",
        ),
    )
    .unwrap();
    assert_eq!(f.pass(&nudger, 3930).await.resumed, 0);
    assert_eq!(nudger.inner.interrupts.load(std::sync::atomic::Ordering::SeqCst), 1);
    let record: serde_json::Value = serde_json::from_str(
        &f.db
            .get_metadata(&format!("kiro_credit_recovery.{}", f.exec))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(record["recovered"], false);
    assert_eq!(f.pass(&nudger, 4050).await.resumed, 0);
    assert_eq!(f.pass(&nudger, 4350).await.escalated, 1);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
    let attention =
        f.db.list_open_attention_items_of_kind(
            boss_engine_storage_values::attention_kinds::KIRO_CREDIT_RECOVERY_ATTENTION_KIND,
        )
        .unwrap();
    assert_eq!(attention.len(), 1);
}

#[tokio::test]
async fn silent_retry_loop_skips_reap_when_deadline_has_no_newer_429() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let log = silent_retry_log(&home, &silent_retry_rows("2026-12-11T09:14:52Z"));
    let nudger = KiroNudger {
        pane: "Kiro is working · 32m".into(),
        ..f.nudger(true)
    };
    f.pass(&nudger, 300).await;
    assert!(f.db.list_driver_exhaustion().unwrap().contains_key("kiro"));
    std::fs::write(&log, silent_retry_rows("2026-12-11T09:14:52Z")).unwrap();
    assert_eq!(f.pass(&nudger, 3900).await.resumed, 0);
    assert!(f.reaper.reaped_ids().await.is_empty());
    assert_eq!(f.db.get_execution(&f.exec).unwrap().status, ExecutionStatus::Running);
}

#[tokio::test]
async fn ordinary_http_429_with_long_hint_does_not_hold_dispatch() {
    let f = silent_working_fixture().await;
    let home = crate::driver::kiro::kiro_home_for_run(&f.exec).unwrap();
    let error = serde_json::json!({
        "turnId": "silent-turn", "timestamp": "2026-12-11T09:14:52Z",
        "message": r#"q.create_response.http_error {"statusCode":429,"retryAfterHintMs":3600000}"#
    });
    silent_retry_log(&home, &format!("{error}\n{error}\n"));
    let nudger = KiroNudger {
        pane: "Kiro is working".into(),
        ..f.nudger(false)
    };
    f.pass(&nudger, 0).await;
    assert!(f.db.list_driver_exhaustion().unwrap().is_empty());
}

#[tokio::test]
async fn a_pane_refusal_after_later_progress_starts_a_new_backoff() {
    let f = Fixture::new(&[]).await;
    let nudger = f.nudger(false);
    f.pass(&nudger, 0).await;
    f.pass(&nudger, 300).await;
    std::fs::write(
        &f.transcript,
        r#"{"id":"next-turn","payload":{"type":"turn_start","turnId":"next"}}"#,
    )
    .unwrap();
    assert_eq!(f.pass(&nudger, 360).await.nudged, 0);
    let healthy = KiroNudger {
        pane: "> ask a question or describe a task".into(),
        ..f.nudger(false)
    };
    f.pass(&healthy, 380).await;
    assert_eq!(f.pass(&nudger, 400).await.resumed, 0);
    assert_eq!(
        f.db.list_driver_exhaustion().unwrap()["kiro"].until_epoch_s,
        f.clock + 700
    );
    assert_eq!(f.pass(&nudger, 699).await.nudged, 0);
    assert_eq!(f.pass(&nudger, 700).await.nudged, 1);
}

#[path = "kiro_credit_regression_tests.rs"]
mod regressions;

#[path = "kiro_network_recovery_tests.rs"]
mod network_tests;

#[path = "kiro_throttle_turn_tests.rs"]
mod throttle_turn_tests;
