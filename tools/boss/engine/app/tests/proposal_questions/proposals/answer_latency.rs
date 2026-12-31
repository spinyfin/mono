//! A person's answer to a question card does not wait for the scheduler's
//! queued-display pass, or for the launch of work the answer created.
//!
//! The pass recomputes every queued card's label inside one read transaction
//! and holds its connection throughout. It runs on its own read-only
//! connection because that hold lasts for every queued card, and on the
//! shared connection that time would be added to every mutation that arrives
//! mid-pass. Launching the run an answer created (workspace lease, pane
//! spawn) runs off the session handler after the reply is enqueued.

use super::*;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use boss_execution_contracts::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};

/// Hang guards, not latency requirements. The answer guard fires first so the
/// test can release held work and report a dependency regression without hanging.
const WAIT_LIMIT: Duration = Duration::from_secs(60);
const PASS_HOLD_LIMIT: Duration = Duration::from_secs(120);

/// Holds a queued-display pass inside its first statement, on its connection.
#[derive(Default)]
struct PassGate {
    /// (the pass reached the gate, the pass may continue)
    state: Mutex<(bool, bool)>,
    changed: Condvar,
    timed_out: AtomicBool,
}

impl PassGate {
    /// Called from the pass's connection as its statements run.
    fn hold(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        let deadline = Instant::now() + PASS_HOLD_LIMIT;
        while !state.1 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                self.timed_out.store(true, Ordering::SeqCst);
                break;
            };
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        // A pass held once runs to completion.
        state.1 = true;
    }

    fn reached(&self) -> bool {
        self.state.lock().unwrap().0
    }

    fn is_held(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.0 && !state.1
    }

    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_is_not_queued_behind_a_slow_queued_display_pass() {
    let (state, _dir, asking, task_id) = parked_question_task().await;
    let coordinator = state.execution_coordinator.clone();

    // A slow pass: every statement it runs on its connection stops at the gate.
    let gate = Arc::new(PassGate::default());
    let display_db = coordinator.queued_display_db();
    display_db.connect().unwrap().progress_handler(
        1,
        Some({
            let gate = gate.clone();
            move || {
                gate.hold();
                false
            }
        }),
    );
    let pass = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            let mut displays = None;
            coordinator
                .refresh_queued_displays(&mut displays, boss_engine_utils::epoch_time::now_epoch_secs())
                .await;
            displays
        }
    });
    tokio::time::timeout(WAIT_LIMIT, async {
        while !gate.reached() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the queued-display pass must read through the connection it is given");

    // The click, while the pass is still holding its connection.
    let reply = tokio::time::timeout(WAIT_LIMIT, answer_question(&state, &task_id, true)).await;
    if reply.is_err() {
        gate.release();
    }
    let reply = reply.expect("answer waited for the held queued-display pass; the test has not released it");
    assert!(
        !gate.timed_out.load(Ordering::SeqCst),
        "queued-display hold safety net expired before the test released it"
    );
    assert!(
        gate.is_held(),
        "the queued-display gate must still be held after the reply"
    );

    let FrontendEvent::WorkItemUpdated { item } = reply else {
        panic!("expected the answered card, got {reply:?}");
    };
    let (boss_protocol::WorkItem::Task(card) | boss_protocol::WorkItem::Chore(card)) = item else {
        panic!("expected the answered task");
    };
    assert_eq!(card.id, task_id);
    assert!(card.operator_question.is_none(), "the reply clears the question card");
    assert!(
        !pass.is_finished(),
        "the queued-display pass must still be pending after the reply"
    );
    assert_eq!(
        resume_after_answer(&state, &task_id, &asking),
        1,
        "the answer is durable: it minted the run that carries it"
    );

    gate.release();
    let displays = tokio::time::timeout(WAIT_LIMIT, pass)
        .await
        .expect("queued-display pass did not complete after release")
        .unwrap();
    display_db.connect().unwrap().progress_handler(0, None::<fn() -> bool>);
    assert!(
        displays.is_some(),
        "the held pass still completes and seeds its snapshot"
    );
}

/// First workspace lease returns at once; later leases wait until [`Self::release`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct HeldLeaseCube {
    leases: AtomicUsize,
    hold_started: AtomicBool,
    hold_finished: AtomicBool,
    released: AtomicBool,
    timed_out: AtomicBool,
    release: Notify,
}

impl HeldLeaseCube {
    fn new() -> Self {
        Self {
            leases: AtomicUsize::new(0),
            hold_started: AtomicBool::new(false),
            hold_finished: AtomicBool::new(false),
            released: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
            release: Notify::new(),
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }
}

boss_engine_runtime::stub_cube_client! { [boss_execution_contracts] HeldLeaseCube {
    async fn ensure_repo(&self, _origin: &str) -> anyhow::Result<CubeRepoHandle> {
        Ok(CubeRepoHandle {
            repo_id: "test-repo".to_owned(),
        })
    }
    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        prefer_workspace_id: Option<&str>,
        _allow_dirty: bool,
        _exclude_workspace_ids: &[&str],
    ) -> anyhow::Result<CubeWorkspaceLease> {
        if self.leases.fetch_add(1, Ordering::SeqCst) > 0 {
            self.hold_started.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + PASS_HOLD_LIMIT;
            while !self.released.load(Ordering::SeqCst) {
                // Register before checking release, so notify_waiters cannot be lost.
                let notified = self.release.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.released.load(Ordering::SeqCst) {
                    break;
                }
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    self.timed_out.store(true, Ordering::SeqCst);
                    anyhow::bail!("cube lease hold safety net expired before the test released it");
                };
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(left) => {
                        self.timed_out.store(true, Ordering::SeqCst);
                        anyhow::bail!("cube lease hold safety net expired before the test released it");
                    }
                }
            }
            self.hold_finished.store(true, Ordering::SeqCst);
        }
        let workspace_id = prefer_workspace_id
            .map(str::to_owned)
            .unwrap_or_else(|| "test-workspace-001".to_owned());
        Ok(CubeWorkspaceLease {
            lease_id: "test-lease-1".to_owned(),
            workspace_path: std::path::PathBuf::from(format!("/tmp/{workspace_id}")),
            workspace_id,
            dirty_verified: None,
        })
    }
    async fn create_change(
        &self,
        _workspace_path: &Path,
        _title: &str,
    ) -> anyhow::Result<CubeChangeHandle> {
        Ok(CubeChangeHandle {
            change_id: "test-change-1".to_owned(),
        })
    }
    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> anyhow::Result<()> {
        Ok(())
    }
    async fn goto_workspace_revision(&self, _workspace_path: &Path, _sha: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn release_workspace(&self, _lease_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn workspace_status(
        &self,
        workspace_path: &Path,
    ) -> anyhow::Result<CubeWorkspaceStatus> {
        Ok(CubeWorkspaceStatus::builder()
            .workspace_id("test-workspace-001")
            .workspace_path(workspace_path.to_path_buf())
            .state("leased")
            .lease_id("test-lease-1")
            .holder("boss/0")
            .task("test task")
            .leased_at_epoch_s(1_700_000_000)
            .lease_expires_at_epoch_s(1_700_001_800)
            .build())
    }
    async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: Option<u64>) -> anyhow::Result<()> {
        Ok(())
    }
    async fn force_release_lease(&self, _lease_id: &str, _reason: Option<&str>) -> anyhow::Result<()> {
        Ok(())
    }
    async fn list_workspaces(&self) -> anyhow::Result<Vec<CubeWorkspaceStatus>> {
        Ok(vec![])
    }
    async fn list_repos(&self) -> anyhow::Result<Vec<CubeRepoSummary>> {
        Ok(vec![])
    }
}}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_launches_work_is_not_queued_behind_a_slow_cube_lease() {
    let cube = Arc::new(HeldLeaseCube::new());
    let (state, _dir, asking, task_id, _runner) =
        super::force_launched_resume::force_launched_question_with(cube.clone()).await;

    let reply = tokio::time::timeout(WAIT_LIMIT, answer_question(&state, &task_id, true)).await;
    if reply.is_err() {
        cube.release();
    }
    let reply = reply.expect("answer waited for the held cube lease; the test has not released it");

    tokio::time::timeout(WAIT_LIMIT, async {
        while !cube.hold_started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the launched resume must reach cube lease after the reply");

    assert!(
        !cube.timed_out.load(Ordering::SeqCst),
        "cube lease hold safety net expired before the test released it"
    );
    assert!(
        !cube.released.load(Ordering::SeqCst),
        "only the test may release the lease after the reply"
    );

    let FrontendEvent::WorkItemUpdated { item } = reply else {
        panic!("expected the answered card, got {reply:?}");
    };
    let (boss_protocol::WorkItem::Task(card) | boss_protocol::WorkItem::Chore(card)) = item else {
        panic!("expected the answered task");
    };
    assert_eq!(card.id, task_id);
    assert!(card.operator_question.is_none(), "the reply clears the question card");
    assert!(
        !cube.hold_finished.load(Ordering::SeqCst),
        "the cube lease must still be held after the reply"
    );
    assert!(
        state
            .execution_coordinator
            .inflight_dispatches()
            .is_work_item_dispatching(&task_id),
        "the first poll of launch_answered_work must take the dispatch reservation before the reply"
    );
    assert_eq!(
        resume_after_answer(&state, &task_id, &asking),
        1,
        "the answer is durable: it minted the run that carries it"
    );

    cube.release();
    tokio::time::timeout(WAIT_LIMIT, async {
        while !cube.hold_finished.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the held cube lease must complete after release");
}

fn resume_after_answer(state: &ServerState, task_id: &str, asking: &str) -> usize {
    state
        .work_db
        .list_executions(Some(task_id))
        .unwrap()
        .into_iter()
        .filter(|execution| execution.id != asking)
        .count()
}
