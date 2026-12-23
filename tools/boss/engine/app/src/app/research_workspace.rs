//! Engine-mediated Cube research workspace lease and release for interactive
//! coordinator research subagents (`bossctl workspace lease` / `release`).
//!
//! Running `cube workspace lease` or `cube workspace release` directly inside a
//! Codex coordinator or research child hits `[permissions.boss-coordinator.filesystem]`
//! credential denies (`~/.ssh = "deny"`), which Codex keeps enforced even when a
//! command runs with approved escalation. The lifecycle lives in
//! `boss_engine_research_workspace`; this handler decides who may ask, samples
//! the kill switch and routes the response.

use std::collections::HashMap;

use boss_engine_research_workspace::{ResearchLeaseStore, ResearchWorkspaces};
use boss_protocol::ResearchWorkspaceOperation;

use super::*;

const RESEARCH_LEASES_META_KEY: &str = "coordinator_research_leases";

/// The instructions that applied before engine-mediated leases, returned when
/// the kill switch is off so running sessions can follow them at once.
const DIRECT_CUBE_INSTRUCTIONS: &str = "Lease directly instead: run `cube workspace lease --json --task \"<summary>\" <repo>` \
     from `~`, then use the returned workspace path. Work read-only there: `jj git fetch`, then `jj new main` or check \
     out the PR revision; no file edits, pushes, or PRs. Release the lease with `cube workspace release --lease <uuid>` \
     before returning, including on error.";

struct WorkDbResearchLeases<'a>(&'a WorkDb);

impl ResearchLeaseStore for WorkDbResearchLeases<'_> {
    fn load_record(&self) -> anyhow::Result<Option<String>> {
        self.0.get_metadata(RESEARCH_LEASES_META_KEY)
    }

    fn save_record(&self, record: &str) -> anyhow::Result<()> {
        self.0.set_metadata(RESEARCH_LEASES_META_KEY, record)
    }

    fn worker_leases(&self) -> anyhow::Result<HashMap<String, String>> {
        self.0.lease_to_execution_map()
    }
}

pub(super) async fn handle_research_workspace(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::ResearchWorkspace { operation } = req else {
        unreachable!()
    };

    let peer_class = server_state.classify_peer(peer_pid);
    if matches!(
        peer_class,
        PeerClass::Worker { .. } | PeerClass::Progression { .. } | PeerClass::BackgroundCoordinator
    ) || !server_state.authorize_rpc(RpcTier::AppOrBoss, peer_pid)
    {
        tracing::warn!(
            peer_pid = ?peer_pid,
            peer_class = ?peer_class,
            "research_workspace rejected: caller is confined or failed AppOrBoss tier",
        );
        send_response(
            &sink,
            &request_id,
            FrontendEvent::Error {
                message:
                    "research_workspace is not permitted for worker, progression, or background coordinator sessions"
                        .to_owned(),
            },
        );
        return;
    }

    let caller_instance = server_state.coordinator_instance_for_pid(peer_pid);
    let store = WorkDbResearchLeases(&server_state.work_db);
    let workspaces = ResearchWorkspaces::new(
        &server_state.cube_client,
        &store,
        &server_state.coordinator.research_lease_lock,
    );
    let result = match operation {
        ResearchWorkspaceOperation::Lease {
            repo,
            task,
            pr,
            revision,
        } => {
            if server_state
                .feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_RESEARCH_WORKSPACE_LEASES_FLAG)
            {
                workspaces
                    .lease(caller_instance, &repo, &task, pr, revision.as_deref())
                    .await
            } else {
                Err(format!(
                    "research workspace leases are disabled by feature flag `{}`. {DIRECT_CUBE_INSTRUCTIONS}",
                    boss_feature_flags::COORDINATOR_RESEARCH_WORKSPACE_LEASES_FLAG
                ))
            }
        }
        ResearchWorkspaceOperation::Release { lease_id } => {
            workspaces.release(caller_instance.as_deref(), &lease_id).await
        }
    };

    match result {
        Ok(outcome) => {
            send_response(&sink, &request_id, FrontendEvent::ResearchWorkspaceResult { outcome });
        }
        Err(message) => {
            send_response(&sink, &request_id, FrontendEvent::WorkError { message });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::AtomicUsize;

    use anyhow::anyhow;
    use boss_execution_contracts::{CubeRepoSummary, CubeWorkspaceLease};
    use boss_protocol::ResearchWorkspaceOutcome;
    use boss_work_db::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};

    use super::*;

    /// Lifecycle behaviour is tested in `boss_engine_research_workspace`; this
    /// fake only needs to drive the handler's gates.
    #[derive(Default)]
    struct RecordingResearchCube {
        leased: AtomicUsize,
        fail_goto: AtomicBool,
        fail_release: AtomicBool,
        released: StdMutex<Vec<String>>,
    }

    boss_execution_contracts::stub_cube_client! { RecordingResearchCube {
        async fn lease_workspace(
            &self,
            _repo_id: &str,
            _task: &str,
            _prefer: Option<&str>,
            _allow_dirty: bool,
            _exclude: &[&str],
        ) -> anyhow::Result<CubeWorkspaceLease> {
            let n = self.leased.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(CubeWorkspaceLease {
                lease_id: format!("lease-{n}"),
                workspace_id: format!("mono-agent-{n}"),
                workspace_path: PathBuf::from(format!("/tmp/cube-ws/mono-agent-{n}")),
                dirty_verified: None,
            })
        }
        async fn goto_workspace(&self, _workspace_path: &std::path::Path, _pr: u64) -> anyhow::Result<()> {
            if self.fail_goto.load(Ordering::SeqCst) {
                return Err(anyhow!("simulated goto failure"));
            }
            Ok(())
        }
        async fn release_workspace(&self, lease_id: &str) -> anyhow::Result<()> {
            if self.fail_release.load(Ordering::SeqCst) {
                return Err(anyhow!("simulated release failure"));
            }
            self.released.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
        async fn list_repos(&self) -> anyhow::Result<Vec<CubeRepoSummary>> {
            Ok(vec![CubeRepoSummary {
                repo_id: "mono".to_owned(),
                origin: "git@github.com:spinyfin/mono.git".to_owned(),
                main_branch: "main".to_owned(),
                workspace_root: PathBuf::from("/tmp/cube-ws"),
                workspace_prefix: "mono-agent-".to_owned(),
                source: None,
            }])
        }
    } }

    struct Harness {
        cube: Arc<RecordingResearchCube>,
        state: Arc<ServerState>,
        sink: Arc<SessionSink>,
        boss_pid: libc::pid_t,
        _dir: tempfile::TempDir,
    }

    impl Harness {
        fn new() -> Self {
            let cube = Arc::new(RecordingResearchCube::default());
            let (state, dir) = super::super::tests::test_server_state_with_overrides(
                ServerStateOverrides::builder()
                    .cube_client(cube.clone() as Arc<dyn CubeClient>)
                    .execution_runner(
                        Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner) as Arc<dyn ExecutionRunner>
                    )
                    .build(),
            );
            let boss_pid = std::process::id() as libc::pid_t;
            state.set_boss_pid(boss_pid);
            Self {
                cube,
                state,
                sink: super::super::tests::make_session_sink(),
                boss_pid,
                _dir: dir,
            }
        }

        async fn send(&self, peer_pid: libc::pid_t, operation: ResearchWorkspaceOperation) -> FrontendEvent {
            let dispatch = Dispatch::builder()
                .server_state(self.state.clone())
                .work_db(self.state.work_db.clone())
                .sink(self.sink.clone())
                .session_id("test-session")
                .request_id("research")
                .peer_pid(peer_pid)
                .recv_instant(Instant::now())
                .decode_ms(0.0)
                .build();
            handle_research_workspace(dispatch, FrontendRequest::ResearchWorkspace { operation }).await;
            self.sink.next().await.unwrap().payload
        }
    }

    fn lease(pr: Option<u64>) -> ResearchWorkspaceOperation {
        ResearchWorkspaceOperation::Lease {
            repo: "spinyfin/mono".to_owned(),
            task: "capacity metrics".to_owned(),
            pr,
            revision: None,
        }
    }

    fn release(lease_id: &str) -> ResearchWorkspaceOperation {
        ResearchWorkspaceOperation::Release {
            lease_id: lease_id.to_owned(),
        }
    }

    fn released(event: &FrontendEvent) -> bool {
        matches!(
            event,
            FrontendEvent::ResearchWorkspaceResult {
                outcome: ResearchWorkspaceOutcome::Released { .. }
            }
        )
    }

    #[tokio::test]
    async fn confined_peers_can_neither_lease_nor_release() {
        let harness = Harness::new();
        let leased = harness.send(harness.boss_pid, lease(None)).await;
        assert!(
            matches!(leased, FrontendEvent::ResearchWorkspaceResult { .. }),
            "{leased:?}"
        );

        let product = create_test_product(&harness.state.work_db);
        let chore = create_test_chore(&harness.state.work_db, &product.id, "confined");
        let exec = create_ready_chore_execution(&harness.state.work_db, &chore.id);
        // The registry keeps one process per run, so each tier needs its own.
        let other = create_test_chore(&harness.state.work_db, &product.id, "progression");
        let progression = create_ready_chore_execution(&harness.state.work_db, &other.id);
        let mut children: Vec<_> = (0..3)
            .map(|_| {
                std::process::Command::new("/bin/sleep")
                    .arg("60")
                    .spawn()
                    .expect("spawn peer process")
            })
            .collect();
        let pids: Vec<libc::pid_t> = children.iter().map(|child| child.id() as libc::pid_t).collect();
        harness.state.worker_registry.register(pids[0], &exec.id);
        harness
            .state
            .worker_registry
            .register_progression(pids[1], &progression.id, &harness.state.work_db)
            .unwrap();
        harness.state.set_bg_coordinator_pid(Some(pids[2]));

        let classes: Vec<PeerClass> = pids.iter().map(|pid| harness.state.classify_peer(Some(*pid))).collect();
        assert!(
            matches!(
                classes.as_slice(),
                [
                    PeerClass::Worker { .. },
                    PeerClass::Progression { .. },
                    PeerClass::BackgroundCoordinator
                ]
            ),
            "{classes:?}"
        );
        let mut events = Vec::new();
        for pid in &pids {
            events.push(harness.send(*pid, lease(None)).await);
            events.push(harness.send(*pid, release("lease-1")).await);
        }
        for child in &mut children {
            let _ = child.kill();
            let _ = child.wait();
        }
        for event in events {
            assert!(matches!(event, FrontendEvent::Error { .. }), "{event:?}");
        }
        assert_eq!(harness.cube.leased.load(Ordering::SeqCst), 1);
        assert!(harness.cube.released.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn kill_switch_refuses_leases_with_direct_cube_instructions_but_allows_release() {
        let harness = Harness::new();
        harness.send(harness.boss_pid, lease(None)).await;
        harness
            .state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG, false)
            .unwrap();
        // Automatic review is a separate switch and leaves leasing alone.
        let event = harness.send(harness.boss_pid, lease(None)).await;
        assert!(
            matches!(event, FrontendEvent::ResearchWorkspaceResult { .. }),
            "{event:?}"
        );

        harness
            .state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_RESEARCH_WORKSPACE_LEASES_FLAG, false)
            .unwrap();
        match harness.send(harness.boss_pid, lease(None)).await {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains(DIRECT_CUBE_INSTRUCTIONS), "{message}");
            }
            other => panic!("expected kill-switch refusal, got {other:?}"),
        }
        assert_eq!(harness.cube.leased.load(Ordering::SeqCst), 2);
        assert!(released(&harness.send(harness.boss_pid, release("lease-1")).await));
    }

    #[tokio::test]
    async fn a_failed_cleanup_can_be_released_through_the_handler_later() {
        let harness = Harness::new();
        harness.cube.fail_goto.store(true, Ordering::SeqCst);
        harness.cube.fail_release.store(true, Ordering::SeqCst);
        match harness.send(harness.boss_pid, lease(Some(7))).await {
            FrontendEvent::WorkError { message } => assert!(message.contains("lease-1"), "{message}"),
            other => panic!("expected WorkError, got {other:?}"),
        }

        harness.cube.fail_release.store(false, Ordering::SeqCst);
        assert!(released(&harness.send(harness.boss_pid, release("lease-1")).await));
        assert_eq!(*harness.cube.released.lock().unwrap(), ["lease-1"]);
    }
}
