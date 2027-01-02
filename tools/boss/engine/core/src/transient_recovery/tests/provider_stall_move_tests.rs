//! A run that a provider keeps refusing for a rate limit moves to another
//! provider after ten minutes without a completed tool call.

use boss_engine_recovery::execution_bookmark::{self, Jj, LocalJj};
use boss_engine_test_git::jj::JjRepo;
use boss_protocol::DriverTrafficSplit;

use super::*;
use crate::execution_bookmark_recovery::RECOVERY_FAILED;

const UNSAVED: &str = "uncommitted.txt";
const PR: &str = "https://github.com/example/repo/pull/1";

/// An unpinned run allocated to Kiro, working in a real jj workspace.
struct Stalled {
    f: Fixture,
    repo: JjRepo,
    work: String,
    slot: u8,
    rows: Vec<String>,
}

#[derive(Clone, Copy)]
struct Setup {
    /// Claude is funded, so there is somewhere to move to.
    alternative: bool,
    /// The run's recovery store is recorded, so its work can be saved.
    saveable: bool,
}

const MOVABLE: Setup = Setup {
    alternative: true,
    saveable: true,
};

fn fund(db: &WorkDb, kiro: u8, claude: u8) {
    db.set_driver_traffic_split(DriverTrafficSplit {
        kiro,
        claude,
        ..Default::default()
    })
    .unwrap();
}

/// Cube still lists the run's workspace as leased to it, as it does for a live worker.
fn leasing(workspace: &std::path::Path) -> RecordingCube {
    RecordingCube {
        listed: vec![
            boss_host_execution::types::CubeWorkspaceStatus::builder()
                .workspace_id("mono-agent-007")
                .workspace_path(workspace.to_path_buf())
                .state("leased")
                .lease_id("lease-1")
                .build(),
        ],
        ..Default::default()
    }
}

impl Stalled {
    async fn new(setup: Setup) -> Self {
        let (dir, db) = open_db();
        let product = create_product(&db);
        // Allocated, not pinned: all traffic goes to Kiro when the run starts.
        fund(&db, 100, 0);
        let work = create_active_chore(&db, &product, "stalled on a rate limit");
        let transcript = write_transcript(&dir, "kiro.jsonl", &[]);
        let repo = JjRepo::new(dir.path());
        let db = Arc::new(db);
        let exec = create_running_execution(&db, &work, &transcript, 2);
        assert_eq!(
            crate::driver_transcript::driver_for_spawned_execution(&db, &exec)
                .unwrap()
                .descriptor()
                .name,
            "kiro"
        );
        if setup.alternative {
            // Kiro keeps nearly all the traffic: only the exclusion of the
            // refusing provider makes Claude the certain choice.
            fund(&db, 99, 1);
        }
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET workspace_path = ?2 WHERE id = ?1",
                rusqlite::params![exec, repo.worker.to_str().unwrap()],
            )
            .unwrap();
        if setup.saveable {
            let record = boss_engine_recovery_fixtures::create(&LocalJj, &repo.worker, &exec, "local")
                .await
                .unwrap();
            db.record_execution_bookmark(&record).unwrap();
        }
        std::fs::write(repo.worker.join(UNSAVED), "work in progress").unwrap();
        let live = LiveWorkerStateRegistry::new();
        let coordinator = make_coordinator(db.clone(), 2);
        let worker = coordinator.worker_pool().claim_worker(&exec, None).await.unwrap();
        let slot = boss_execution_contracts::slot_id_from_worker_id(&worker).unwrap();
        register_idle_slot(&live, slot, &exec, &work);
        Self {
            f: Fixture {
                _dir: dir,
                db,
                live,
                coordinator,
                exec,
                transcript,
                reaper: RecordingReaper::new(),
                clock: now(),
                throttle: Default::default(),
                cube: leasing(&repo.worker),
            },
            repo,
            work,
            slot,
            rows: Vec::new(),
        }
    }

    fn append(&mut self, row: serde_json::Value) {
        self.rows.push(row.to_string());
        std::fs::write(&self.f.transcript, format!("{}\n", self.rows.join("\n"))).unwrap();
    }

    fn refuse(&mut self, message: &str) {
        let id = format!("error-{}", self.rows.len());
        self.append(serde_json::json!({"id": id, "payload": {"type": "error", "message": message}}));
    }

    /// A resume or a prompt starts a turn, which is not progress by itself.
    fn start_turn(&mut self) {
        let id = format!("turn-{}", self.rows.len());
        self.append(serde_json::json!({"id": id, "payload": {"type": "turn_start", "turnId": id}}));
    }

    /// What an engine restart forgets.
    fn restart_engine(&mut self) {
        self.f.throttle = Default::default();
        let live = LiveWorkerStateRegistry::new();
        register_idle_slot(&live, self.slot, &self.f.exec, &self.work);
        self.f.live = live;
    }

    /// Two refusals five and a half minutes apart, the second after a turn that
    /// something else started.
    async fn refused_twice(&mut self, nudger: &KiroNudger) {
        self.refuse(MESSAGE);
        self.f.pass(nudger, 0).await;
        assert_eq!(self.f.pass(nudger, 300).await.nudged, 1);
        self.start_turn();
        self.refuse(MESSAGE);
        self.f.pass(nudger, 330).await;
    }

    fn successor(&self) -> Option<WorkExecution> {
        self.f
            .db
            .list_executions(Some(&self.work))
            .unwrap()
            .into_iter()
            .find(|execution| execution.id != self.f.exec)
    }

    async fn assert_kept(&self) {
        assert!(self.f.reaper.reaped_ids().await.is_empty());
        assert_eq!(
            self.f.db.get_execution(&self.f.exec).unwrap().status,
            ExecutionStatus::Running
        );
        assert!(self.successor().is_none());
    }

    async fn assert_moved(&self) -> WorkExecution {
        assert_eq!(self.f.reaper.reaped_ids().await, vec![self.f.exec.clone()]);
        assert_eq!(
            self.f.db.get_execution(&self.f.exec).unwrap().status,
            ExecutionStatus::Orphaned
        );
        let successor = self.successor().expect("the work starts again");
        let (driver, held_until): (String, Option<String>) = self
            .f
            .db
            .connect()
            .unwrap()
            .query_row(
                "SELECT driver, dispatch_not_before FROM work_executions WHERE id = ?1",
                [&successor.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(driver, "claude");
        assert_eq!(held_until, None, "the refusing provider's backoff does not hold it");
        successor
    }
}

#[tokio::test]
async fn repeated_refusals_move_the_run_at_ten_minutes_with_its_uncommitted_work() {
    let mut s = Stalled::new(MOVABLE).await;
    s.f.db.record_merge_intent(&s.work, PR, Some("head")).unwrap();
    let nudger = s.f.nudger(false);
    s.refused_twice(&nudger).await;

    // The ten minutes are persisted, so a restart does not reset them.
    s.restart_engine();
    s.f.pass(&nudger, 599).await;
    s.assert_kept().await;
    s.f.pass(&nudger, 600).await;

    let successor = s.assert_moved().await;
    assert_eq!(successor.transient_failure_count, 2, "a move is not a retry");
    assert!(
        s.f.db.active_merge_intent(&s.work, PR).unwrap().is_some(),
        "the merge request stands"
    );
    assert!(s.f.db.preserved_tip(&s.f.exec).unwrap().is_some());
    let saved = LocalJj
        .run(
            &s.repo.repo,
            &[
                "file",
                "show",
                "-r",
                &execution_bookmark::preserved_name(&s.f.exec),
                &format!("root:{UNSAVED}"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(saved.trim(), "work in progress");
}

#[tokio::test]
async fn a_retry_hint_longer_than_ten_minutes_moves_at_once() {
    let mut s = Stalled::new(MOVABLE).await;
    let nudger = s.f.nudger(false);
    s.refuse("credit_consumption_rate_exceeded retryAfterHintMs: 900000");
    s.f.pass(&nudger, 0).await;
    s.assert_moved().await;
}

#[tokio::test]
async fn a_quota_class_retry_hint_moves_without_holding_the_successor() {
    let mut s = Stalled::new(MOVABLE).await;
    let nudger = s.f.nudger(false);
    s.refuse("credit_consumption_rate_exceeded retryAfterHintMs: 3600000");
    s.f.pass(&nudger, 0).await;
    s.assert_moved().await;
}

#[tokio::test]
async fn a_completed_tool_call_restarts_the_ten_minutes() {
    let mut s = Stalled::new(MOVABLE).await;
    let nudger = s.f.nudger(false);
    s.refuse(MESSAGE);
    s.f.pass(&nudger, 0).await;
    assert_eq!(s.f.pass(&nudger, 300).await.nudged, 1);
    s.f.live.set_last_tool_ended_at_for_test(s.slot, "2027-01-01T00:00:00Z");
    s.start_turn();
    s.f.pass(&nudger, 400).await;
    s.refuse(MESSAGE);
    s.f.pass(&nudger, 500).await;

    // More than ten minutes after the first refusal, but not after this one.
    s.f.pass(&nudger, 700).await;
    s.assert_kept().await;
    s.f.pass(&nudger, 1_100).await;
    s.assert_moved().await;
}

async fn assert_resumed_in_place_past_ten_minutes(s: &mut Stalled) {
    let nudger = s.f.nudger(false);
    s.refused_twice(&nudger).await;
    assert_eq!(s.f.pass(&nudger, 630).await.nudged, 1);
    s.start_turn();
    s.refuse(MESSAGE);
    s.f.pass(&nudger, 660).await;
    s.assert_kept().await;
}

#[tokio::test]
async fn pinned_work_keeps_its_provider_and_resumes_in_place() {
    let mut s = Stalled::new(MOVABLE).await;
    s.f.db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET driver = 'kiro' WHERE id = ?1", [&s.work])
        .unwrap();
    assert_resumed_in_place_past_ten_minutes(&mut s).await;
}

#[tokio::test]
async fn work_no_other_provider_can_take_resumes_in_place() {
    let mut s = Stalled::new(Setup {
        alternative: false,
        ..MOVABLE
    })
    .await;
    assert_resumed_in_place_past_ten_minutes(&mut s).await;
}

#[tokio::test]
async fn a_run_whose_work_cannot_be_saved_is_kept_and_reported() {
    let mut s = Stalled::new(Setup {
        saveable: false,
        ..MOVABLE
    })
    .await;
    let nudger = s.f.nudger(false);
    s.refused_twice(&nudger).await;
    s.f.pass(&nudger, 600).await;
    s.assert_kept().await;
    // Past the backoff and resume-grace deadlines the run is still kept.
    s.f.pass(&nudger, 661).await;
    s.assert_kept().await;
    s.f.pass(&nudger, 960).await;
    s.assert_kept().await;
    assert!(
        s.f.db
            .list_attention_items(&s.f.exec)
            .unwrap()
            .iter()
            .any(|item| item.kind == RECOVERY_FAILED)
    );
}

#[tokio::test]
async fn unsaveable_kiro_run_is_not_ended_by_lost_worker_resume_or_spent_throttle_resumes() {
    // Lost-worker resume error on a non-throttle refusal.
    let mut s = Stalled::new(Setup {
        saveable: false,
        ..MOVABLE
    })
    .await;
    let lost = ResumeError {
        inner: s.f.nudger(false),
        error: ResumeTurnError::WorkerLost("pane vanished".into()),
    };
    s.refuse(MESSAGE);
    s.f.pass(&lost, 0).await;
    s.f.pass(&lost, 600).await;
    s.assert_kept().await;
    s.f.pass(&lost, 700).await;
    s.assert_kept().await;

    // Structured throttle with spent in-place resumes must not escalate.
    let mut t = Stalled::new(Setup {
        saveable: false,
        ..MOVABLE
    })
    .await;
    let nudger = t.f.nudger(false);
    let throttle_event = |id: &str, at: &str| {
        serde_json::json!({
            "id": id,
            "timestamp": at,
            "key": "displayError",
            "value": {
                "errorType": "ClientThrottleError",
                "retryErrorType": "THROTTLING",
                "message": "rate limit exceeded"
            }
        })
    };
    t.append(throttle_event("err-1", "2027-01-01T00:00:00Z"));
    t.append(serde_json::json!({
        "id": "stop-1",
        "timestamp": "2027-01-01T00:00:01Z",
        "payload": {"type": "turn_end", "stopReason": "error"}
    }));
    t.f.pass(&nudger, 0).await;
    let key = format!("kiro_credit_recovery.{}", t.f.exec);
    let mut raw: serde_json::Value = serde_json::from_str(&t.f.db.get_metadata(&key).unwrap().unwrap()).unwrap();
    raw["throttle_resumes"] = serde_json::json!(3);
    t.f.db.set_metadata(&key, &raw.to_string()).unwrap();
    t.f.pass(&nudger, 600).await;
    t.assert_kept().await;
    t.f.pass(&nudger, 700).await;
    t.assert_kept().await;
}

#[tokio::test]
async fn pane_only_refusal_suppresses_hang_prompt_and_moves_at_ten_minutes() {
    let s = Stalled::new(MOVABLE).await;
    let nudger = s.f.nudger(false);
    s.f.pass(&nudger, 0).await;
    assert_eq!(s.f.pass(&nudger, 300).await.nudged, 1);
    // Simulate a resumed or hang-prompted turn starting without any completed
    // tool call or assistant line.
    std::fs::write(
        &s.f.transcript,
        r#"{"id":"next-turn","payload":{"type":"turn_start","turnId":"next"}}"#,
    )
    .unwrap();
    s.f.pass(&nudger, 360).await;
    assert!(
        s.f.db.provider_stall(&s.f.exec).unwrap().unwrap().waiting,
        "hang prompt must stay suppressed after a bare turn_start"
    );
    s.f.pass(&nudger, 599).await;
    s.assert_kept().await;
    s.f.pass(&nudger, 600).await;
    s.assert_moved().await;
}

#[tokio::test]
async fn kill_switch_off_resumes_in_place_and_ignores_exclusions() {
    struct FlagOff(KiroNudger);
    #[async_trait]
    impl WorkerNudger for FlagOff {
        fn feature_enabled(&self, name: &str) -> bool {
            name != boss_provider_stall::flags::PROVIDER_STALL_MOVE.name
        }
        fn verified_kiro_resume_enabled(&self) -> bool {
            self.0.verified
        }
        async fn capture_worker(&self, id: &str) -> Result<String, String> {
            self.0.capture_worker(id).await
        }
        async fn nudge_worker(&self, id: &str, msg: String) -> Result<(), String> {
            self.0.nudge_worker(id, msg).await
        }
        async fn resume_failed_turn_worker(
            &self,
            id: &str,
            msg: String,
            interrupted: bool,
        ) -> Result<(), ResumeTurnError> {
            self.0.resume_failed_turn_worker(id, msg, interrupted).await
        }
        async fn interrupt_credit_worker(&self, id: &str) -> Result<(), String> {
            self.0.interrupt_credit_worker(id).await
        }
    }

    let mut s = Stalled::new(MOVABLE).await;
    s.f.db.set_provider_stall_move(false).unwrap();
    let mut exclusions = boss_provider_stall::Exclusions::default();
    exclusions.exclude("kiro", Some(3_600), s.f.clock);
    s.f.db
        .set_metadata(
            &boss_provider_stall::exclusion_key(&s.work),
            &serde_json::to_string(&exclusions).unwrap(),
        )
        .unwrap();
    let nudger = FlagOff(s.f.nudger(false));
    s.refuse("credit_consumption_rate_exceeded retryAfterHintMs: 900000");
    s.f.pass(&nudger, 0).await;
    s.assert_kept().await;
    assert_eq!(s.f.pass(&nudger, 900).await.nudged, 1);
    s.assert_kept().await;
}

struct ClaudeNudger {
    nudged: tokio::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl WorkerNudger for ClaudeNudger {
    async fn nudge_worker(&self, execution_id: &str, _msg: String) -> Result<(), String> {
        self.nudged.lock().await.push(execution_id.to_owned());
        Ok(())
    }
}

async fn setup_non_kiro_claude(saveable: bool, prior_retries: i64) -> (Stalled, ClaudeNudger) {
    let (dir, db) = open_db();
    let product = create_product(&db);
    db.set_driver_traffic_split(DriverTrafficSplit {
        claude: 99,
        codex: 1,
        ..Default::default()
    })
    .unwrap();
    let work = create_active_chore(&db, &product, "non-kiro rate limit");
    let transcript = write_transcript(
        &dir,
        "claude.jsonl",
        &[
            r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: 429 rate_limit_error: Rate limit exceeded"}]}}"#,
        ],
    );
    let repo = JjRepo::new(dir.path());
    let db = Arc::new(db);
    let exec = create_running_execution(&db, &work, &transcript, prior_retries);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET driver = 'claude', workspace_path = ?2 WHERE id = ?1",
            rusqlite::params![exec, repo.worker.to_str().unwrap()],
        )
        .unwrap();
    if saveable {
        let record = boss_engine_recovery_fixtures::create(&LocalJj, &repo.worker, &exec, "local")
            .await
            .unwrap();
        db.record_execution_bookmark(&record).unwrap();
    }
    let live = LiveWorkerStateRegistry::new();
    let coordinator = make_coordinator(db.clone(), 2);
    let worker = coordinator.worker_pool().claim_worker(&exec, None).await.unwrap();
    let slot = boss_execution_contracts::slot_id_from_worker_id(&worker).unwrap();
    register_idle_slot(&live, slot, &exec, &work);
    (
        Stalled {
            f: Fixture {
                _dir: dir,
                db,
                live,
                coordinator,
                exec,
                transcript,
                reaper: RecordingReaper::new(),
                clock: now(),
                throttle: Default::default(),
                cube: leasing(&repo.worker),
            },
            repo,
            work,
            slot,
            rows: Vec::new(),
        },
        ClaudeNudger {
            nudged: Default::default(),
        },
    )
}

#[tokio::test]
async fn non_kiro_run_whose_work_cannot_be_saved_is_nudged_without_ending() {
    let (s, nudger) = setup_non_kiro_claude(false, 0).await;
    s.f.pass(&nudger, 0).await;
    s.assert_kept().await;
    assert_eq!(s.f.pass(&nudger, 600).await.nudged, 1);
    s.assert_kept().await;
    // Bounded interval suppresses an immediate repeat nudge.
    assert_eq!(s.f.pass(&nudger, 660).await.nudged, 0);
    s.assert_kept().await;
    // After the interval elapses, another nudge is sent without ending the run.
    assert_eq!(s.f.pass(&nudger, 900).await.nudged, 1);
    s.assert_kept().await;
}

#[tokio::test]
async fn non_kiro_rate_limit_with_exhausted_retries_waits_to_move_instead_of_escalating() {
    let (s, nudger) = setup_non_kiro_claude(true, 3).await;
    let out = s.f.pass(&nudger, 0).await;
    assert_eq!(out.escalated, 0);
    s.assert_kept().await;
    let out = s.f.pass(&nudger, 599).await;
    assert_eq!(out.escalated, 0);
    s.assert_kept().await;
    s.f.pass(&nudger, 600).await;
    assert_eq!(s.f.reaper.reaped_ids().await, vec![s.f.exec.clone()]);
    assert_eq!(
        s.f.db.get_execution(&s.f.exec).unwrap().status,
        ExecutionStatus::Orphaned
    );
    let successor = s.successor().expect("moved to codex");
    let driver: String =
        s.f.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT driver FROM work_executions WHERE id = ?1",
                [&successor.id],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(driver, "codex");
}
