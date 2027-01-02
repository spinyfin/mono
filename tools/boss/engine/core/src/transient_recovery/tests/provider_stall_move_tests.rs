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
    assert!(
        s.f.db
            .list_attention_items(&s.f.exec)
            .unwrap()
            .iter()
            .any(|item| item.kind == RECOVERY_FAILED)
    );
}
