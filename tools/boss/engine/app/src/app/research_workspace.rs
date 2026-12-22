//! Engine-mediated Cube research workspace lease and release for interactive
//! coordinator research subagents (`bossctl workspace lease` / `release`).
//!
//! Running `cube workspace lease` or `cube workspace release` directly inside a
//! Codex coordinator or research child hits `[permissions.boss-coordinator.filesystem]`
//! credential denies (`~/.ssh = "deny"`), which Codex keeps enforced even when a
//! command runs with approved escalation. Routing research workspace acquisition
//! and release through the engine's `CubeClient` keeps SSH credentials out of
//! coordinator and child sandboxes while enforcing owned-lease tracking and
//! worker-execution lease isolation.

use std::collections::BTreeMap;

use boss_protocol::{ResearchWorkspaceOperation, ResearchWorkspaceOutcome};

use super::*;

const RESEARCH_LEASES_META_KEY: &str = "coordinator_research_leases";

fn load_owned_research_leases(work_db: &WorkDb) -> std::result::Result<BTreeMap<String, Option<String>>, String> {
    match work_db
        .get_metadata(RESEARCH_LEASES_META_KEY)
        .map_err(|err| format!("failed to read research workspace metadata: {err}"))?
    {
        None => Ok(BTreeMap::new()),
        Some(raw) if raw.trim().is_empty() => Ok(BTreeMap::new()),
        Some(raw) => {
            serde_json::from_str(&raw).map_err(|err| format!("failed to parse research workspace metadata: {err}"))
        }
    }
}

fn save_owned_research_leases(
    work_db: &WorkDb,
    leases: &BTreeMap<String, Option<String>>,
) -> std::result::Result<(), String> {
    let serialized = serde_json::to_string(leases)
        .map_err(|err| format!("failed to serialize research workspace metadata: {err}"))?;
    work_db
        .set_metadata(RESEARCH_LEASES_META_KEY, &serialized)
        .map_err(|err| format!("failed to persist research workspace metadata: {err}"))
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
    let result = match operation {
        ResearchWorkspaceOperation::Lease {
            repo,
            task,
            pr,
            revision,
        } => lease_research_workspace(&server_state, caller_instance, &repo, &task, pr, revision.as_deref()).await,
        ResearchWorkspaceOperation::Release { lease_id } => {
            release_research_workspace(&server_state, caller_instance.as_deref(), &lease_id).await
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

async fn lease_research_workspace(
    server_state: &ServerState,
    caller_instance: Option<String>,
    repo: &str,
    task: &str,
    pr: Option<u64>,
    revision: Option<&str>,
) -> std::result::Result<ResearchWorkspaceOutcome, String> {
    if !server_state
        .feature_flags
        .is_enabled(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG)
    {
        return Err(format!(
            "research workspace leases are disabled by feature flag `{}`",
            boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG
        ));
    }

    let repo_trimmed = repo.trim();
    if repo_trimmed.is_empty() {
        return Err("repository must not be empty".to_owned());
    }
    let task_trimmed = task.trim();
    if task_trimmed.is_empty() {
        return Err("task summary must not be empty".to_owned());
    }
    if pr.is_some() && revision.is_some() {
        return Err("--pr and --revision are mutually exclusive".to_owned());
    }
    let revision_trimmed = match revision {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("revision must not be empty".to_owned());
            }
            Some(trimmed)
        }
        None => None,
    };

    let repo_id = boss_engine_runtime::repo_slug::resolve_research_repo_id(&server_state.cube_client, repo_trimmed)
        .await
        .map_err(|err| format!("cube repository resolution failed for {repo_trimmed}: {err:#}"))?;

    let task_label = format!("coordinator research: {task_trimmed}");
    let lease = server_state
        .cube_client
        .lease_workspace(&repo_id, &task_label, None, false, &[])
        .await
        .map_err(|err| format!("cube workspace lease failed for {repo_id}: {err:#}"))?;

    if let Ok(worker_leases) = server_state.work_db.lease_to_execution_map()
        && let Some(exec_id) = worker_leases.get(&lease.lease_id)
    {
        return Err(format!(
            "cube returned lease {} already bound to worker execution {exec_id}; refusing to expose worker lease",
            lease.lease_id
        ));
    }

    if let Some(pr_number) = pr {
        if let Err(err) = server_state
            .cube_client
            .goto_workspace(&lease.workspace_path, pr_number)
            .await
        {
            if let Err(release_err) = server_state.cube_client.release_workspace(&lease.lease_id).await {
                tracing::warn!(
                    lease_id = %lease.lease_id,
                    ?release_err,
                    "research_workspace: cleanup release failed after PR goto error"
                );
            }
            return Err(format!("failed to position workspace on PR #{pr_number}: {err:#}"));
        }
    } else if let Some(rev) = revision_trimmed
        && let Err(err) = server_state
            .cube_client
            .goto_workspace_revision(&lease.workspace_path, rev)
            .await
    {
        if let Err(release_err) = server_state.cube_client.release_workspace(&lease.lease_id).await {
            tracing::warn!(
                lease_id = %lease.lease_id,
                ?release_err,
                "research_workspace: cleanup release failed after revision goto error"
            );
        }
        return Err(format!("failed to position workspace on revision {rev}: {err:#}"));
    }

    {
        let _guard = server_state.coordinator.research_lease_lock.lock().await;
        let mut owned = match load_owned_research_leases(&server_state.work_db) {
            Ok(owned) => owned,
            Err(err) => {
                let _ = server_state.cube_client.release_workspace(&lease.lease_id).await;
                return Err(err);
            }
        };
        owned.insert(lease.lease_id.clone(), caller_instance);
        if let Err(err) = save_owned_research_leases(&server_state.work_db, &owned) {
            let _ = server_state.cube_client.release_workspace(&lease.lease_id).await;
            return Err(err);
        }
    }

    Ok(ResearchWorkspaceOutcome::Leased {
        lease_id: lease.lease_id,
        repo_id,
        workspace_id: lease.workspace_id,
        workspace_path: lease.workspace_path.display().to_string(),
    })
}

async fn release_research_workspace(
    server_state: &ServerState,
    caller_instance: Option<&str>,
    lease_id: &str,
) -> std::result::Result<ResearchWorkspaceOutcome, String> {
    let trimmed = lease_id.trim();
    if trimmed.is_empty() {
        return Err("lease id must not be empty".to_owned());
    }

    if let Some(exec_id) = server_state
        .work_db
        .lease_to_execution_map()
        .map_err(|err| format!("failed to inspect active worker leases: {err}"))?
        .get(trimmed)
    {
        return Err(format!(
            "refusing to release lease {trimmed}: owned by worker execution {exec_id}"
        ));
    }

    {
        let _guard = server_state.coordinator.research_lease_lock.lock().await;
        let owned = load_owned_research_leases(&server_state.work_db)?;
        let Some(recorded_owner) = owned.get(trimmed) else {
            return Err(format!(
                "refusing to release unowned lease {trimmed}: only research leases acquired via `bossctl workspace lease` may be released"
            ));
        };
        if let (Some(owner_inst), Some(caller_inst)) = (recorded_owner.as_deref(), caller_instance)
            && owner_inst != caller_inst
        {
            return Err(format!(
                "refusing to release lease {trimmed}: owned by coordinator instance {owner_inst}"
            ));
        }
    }

    server_state
        .cube_client
        .release_workspace(trimmed)
        .await
        .map_err(|err| format!("cube workspace release failed for {trimmed}: {err:#}"))?;

    {
        let _guard = server_state.coordinator.research_lease_lock.lock().await;
        let mut owned = load_owned_research_leases(&server_state.work_db)?;
        owned.remove(trimmed);
        save_owned_research_leases(&server_state.work_db, &owned)?;
    }

    Ok(ResearchWorkspaceOutcome::Released {
        lease_id: trimmed.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::anyhow;
    use boss_execution_contracts::{CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease};
    use boss_work_db::test_support::{create_ready_chore_execution, create_test_chore, create_test_product};

    use super::*;

    struct RecordingResearchCube {
        repos: Vec<CubeRepoSummary>,
        next_lease: AtomicUsize,
        fail_goto: AtomicBool,
        leases: StdMutex<Vec<(String, String, String)>>,
        gotos: StdMutex<Vec<String>>,
        released: StdMutex<Vec<String>>,
    }

    impl RecordingResearchCube {
        fn new() -> Self {
            Self {
                repos: vec![CubeRepoSummary {
                    repo_id: "mono".to_owned(),
                    origin: "git@github.com:spinyfin/mono.git".to_owned(),
                    main_branch: "main".to_owned(),
                    workspace_root: PathBuf::from("/tmp/cube-ws"),
                    workspace_prefix: "mono-agent-".to_owned(),
                    source: None,
                }],
                next_lease: AtomicUsize::new(1),
                fail_goto: AtomicBool::new(false),
                leases: StdMutex::new(Vec::new()),
                gotos: StdMutex::new(Vec::new()),
                released: StdMutex::new(Vec::new()),
            }
        }
    }

    boss_execution_contracts::stub_cube_client! { RecordingResearchCube {
        async fn ensure_repo(&self, origin: &str) -> anyhow::Result<CubeRepoHandle> {
            Ok(CubeRepoHandle { repo_id: format!("ensured-{origin}") })
        }
        async fn lease_workspace(
            &self,
            repo_id: &str,
            task: &str,
            _prefer: Option<&str>,
            _allow_dirty: bool,
            _exclude: &[&str],
        ) -> anyhow::Result<CubeWorkspaceLease> {
            let n = self.next_lease.fetch_add(1, Ordering::SeqCst);
            let lease_id = format!("00000000-0000-0000-0000-{n:012}");
            let workspace_id = format!("{repo_id}-agent-{n:03}");
            let workspace_path = PathBuf::from(format!("/tmp/cube-ws/{workspace_id}"));
            self.leases
                .lock()
                .unwrap()
                .push((lease_id.clone(), repo_id.to_owned(), task.to_owned()));
            Ok(CubeWorkspaceLease {
                lease_id,
                workspace_id,
                workspace_path,
                dirty_verified: None,
            })
        }
        async fn goto_workspace(&self, workspace_path: &Path, pr: u64) -> anyhow::Result<()> {
            if self.fail_goto.load(Ordering::SeqCst) {
                return Err(anyhow!("simulated goto failure"));
            }
            self.gotos
                .lock()
                .unwrap()
                .push(format!("{}:pr:{pr}", workspace_path.display()));
            Ok(())
        }
        async fn goto_workspace_revision(&self, workspace_path: &Path, sha: &str) -> anyhow::Result<()> {
            if self.fail_goto.load(Ordering::SeqCst) {
                return Err(anyhow!("simulated revision goto failure"));
            }
            self.gotos
                .lock()
                .unwrap()
                .push(format!("{}:rev:{sha}", workspace_path.display()));
            Ok(())
        }
        async fn release_workspace(&self, lease_id: &str) -> anyhow::Result<()> {
            self.released.lock().unwrap().push(lease_id.to_owned());
            Ok(())
        }
        async fn list_repos(&self) -> anyhow::Result<Vec<CubeRepoSummary>> {
            Ok(self.repos.clone())
        }
    } }

    fn make_dispatch(
        state: &Arc<ServerState>,
        sink: &Arc<SessionSink>,
        request_id: &str,
        peer_pid: Option<libc::pid_t>,
    ) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("test-session")
            .request_id(request_id)
            .maybe_peer_pid(peer_pid)
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    #[tokio::test]
    async fn leases_distinct_task_labels_and_slugs_and_enforces_owned_release_and_worker_isolation() {
        let cube = Arc::new(RecordingResearchCube::new());
        let (state, _dir) = super::super::tests::test_server_state_with_overrides(
            ServerStateOverrides::builder()
                .cube_client(cube.clone() as Arc<dyn CubeClient>)
                .execution_runner(
                    Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner) as Arc<dyn ExecutionRunner>
                )
                .build(),
        );
        let self_pid = std::process::id() as libc::pid_t;
        state.set_boss_pid(self_pid);
        let sink = super::super::tests::make_session_sink();

        // 1. Lease with owner/repo slug ("spinyfin/mono") and task label A.
        handle_research_workspace(
            make_dispatch(&state, &sink, "lease-1", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Lease {
                    repo: "spinyfin/mono".to_owned(),
                    task: "Linux worker capacity metrics".to_owned(),
                    pr: None,
                    revision: None,
                },
            },
        )
        .await;
        let FrontendEvent::ResearchWorkspaceResult {
            outcome:
                ResearchWorkspaceOutcome::Leased {
                    lease_id: lease_a,
                    repo_id: repo_a,
                    workspace_id: ws_a,
                    workspace_path: path_a,
                },
        } = sink.next().await.unwrap().payload
        else {
            panic!("expected Leased outcome");
        };
        assert_eq!(repo_a, "mono");
        assert_eq!(ws_a, "mono-agent-001");
        assert_eq!(path_a, "/tmp/cube-ws/mono-agent-001");

        // 2. Lease with bare repo id ("mono"), a DIFFERENT task label B, and --pr positioning.
        handle_research_workspace(
            make_dispatch(&state, &sink, "lease-2", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Lease {
                    repo: "mono".to_owned(),
                    task: "Coordinator prompt parity audit".to_owned(),
                    pr: Some(5216),
                    revision: None,
                },
            },
        )
        .await;
        let FrontendEvent::ResearchWorkspaceResult {
            outcome: ResearchWorkspaceOutcome::Leased { lease_id: lease_b, .. },
        } = sink.next().await.unwrap().payload
        else {
            panic!("expected second Leased outcome");
        };
        assert_ne!(lease_a, lease_b);
        assert_eq!(
            cube.gotos.lock().unwrap().as_slice(),
            &["/tmp/cube-ws/mono-agent-002:pr:5216"]
        );

        // 3. Negative control: unknown/unowned lease cannot be released.
        handle_research_workspace(
            make_dispatch(&state, &sink, "rel-unknown", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: "99999999-9999-9999-9999-999999999999".to_owned(),
                },
            },
        )
        .await;
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains("unowned lease"), "{message}");
            }
            other => panic!("expected WorkError for unowned lease, got {other:?}"),
        }
        assert!(cube.released.lock().unwrap().is_empty());

        // 4. Negative control: active worker execution's lease cannot be released.
        let product = create_test_product(&state.work_db);
        let chore = create_test_chore(&state.work_db, &product.id, "active worker");
        let exec = create_ready_chore_execution(&state.work_db, &chore.id);
        let worker_lease = "worker-lease-1111-2222-3333";
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'running', cube_lease_id = ?1 WHERE id = ?2",
                rusqlite::params![worker_lease, exec.id],
            )
            .unwrap();
        handle_research_workspace(
            make_dispatch(&state, &sink, "rel-worker", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: worker_lease.to_owned(),
                },
            },
        )
        .await;
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkError { message } => {
                assert!(message.contains(&exec.id), "{message}");
            }
            other => panic!("expected WorkError for worker lease, got {other:?}"),
        }
        assert!(cube.released.lock().unwrap().is_empty());

        // 5. Negative control: a worker peer is rejected at the AppOrBoss gate.
        let mut worker_proc = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .expect("spawn short-lived process for live worker pid");
        let worker_pid = worker_proc.id() as libc::pid_t;
        state.worker_registry.register(worker_pid, &exec.id);
        handle_research_workspace(
            make_dispatch(&state, &sink, "worker-peer", Some(worker_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: lease_a.clone(),
                },
            },
        )
        .await;
        let worker_peer_event = sink.next().await.unwrap().payload;
        let _ = worker_proc.kill();
        let _ = worker_proc.wait();
        assert!(
            matches!(worker_peer_event, FrontendEvent::Error { .. }),
            "expected FrontendEvent::Error for worker peer, got {worker_peer_event:?}"
        );
        assert!(cube.released.lock().unwrap().is_empty());

        // 6. Release owned lease A succeeds; a second release of A is then refused as unowned.
        handle_research_workspace(
            make_dispatch(&state, &sink, "rel-a", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: lease_a.clone(),
                },
            },
        )
        .await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::ResearchWorkspaceResult {
                outcome: ResearchWorkspaceOutcome::Released { ref lease_id },
            } if lease_id == &lease_a
        ));
        handle_research_workspace(
            make_dispatch(&state, &sink, "rel-a-twice", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: lease_a.clone(),
                },
            },
        )
        .await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::WorkError { .. }
        ));

        // 7. Kill switch off refuses new leases, while still allowing cleanup release of owned lease B.
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG, false)
            .unwrap();
        handle_research_workspace(
            make_dispatch(&state, &sink, "lease-disabled", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Lease {
                    repo: "spinyfin/mono".to_owned(),
                    task: "Blocked when kill switch off".to_owned(),
                    pr: None,
                    revision: None,
                },
            },
        )
        .await;
        match sink.next().await.unwrap().payload {
            FrontendEvent::WorkError { message } => {
                assert!(
                    message.contains(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG),
                    "{message}"
                );
            }
            other => panic!("expected kill-switch refusal, got {other:?}"),
        }

        handle_research_workspace(
            make_dispatch(&state, &sink, "rel-b", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Release {
                    lease_id: lease_b.clone(),
                },
            },
        )
        .await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::ResearchWorkspaceResult {
                outcome: ResearchWorkspaceOutcome::Released { ref lease_id },
            } if lease_id == &lease_b
        ));
        assert_eq!(cube.released.lock().unwrap().as_slice(), &[lease_a, lease_b]);

        // 8. Positioning error rolls back the newly acquired lease immediately.
        state
            .feature_flags
            .set(boss_feature_flags::COORDINATOR_CODEX_AUTO_REVIEW_FLAG, true)
            .unwrap();
        cube.fail_goto.store(true, Ordering::SeqCst);
        handle_research_workspace(
            make_dispatch(&state, &sink, "lease-goto-fail", Some(self_pid)),
            FrontendRequest::ResearchWorkspace {
                operation: ResearchWorkspaceOperation::Lease {
                    repo: "mono".to_owned(),
                    task: "Failed goto rolls back".to_owned(),
                    pr: None,
                    revision: Some("deadbeef".to_owned()),
                },
            },
        )
        .await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::WorkError { .. }
        ));
        assert_eq!(cube.released.lock().unwrap().len(), 3);
        assert!(load_owned_research_leases(&state.work_db).unwrap().is_empty());
    }
}
