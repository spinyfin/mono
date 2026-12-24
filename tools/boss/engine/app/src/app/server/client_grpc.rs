//! Thin startup adapter from engine state to the independent client router.

use super::*;
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{ClientServer, ClientServerStart, EngineHealth, EngineStatus, ProductSummary, RunningServer};
use boss_work_db::MAIN_COORDINATOR_INSTANCE_ID;

pub(super) async fn start(
    state: Arc<ServerState>,
    socket: &std::path::Path,
    isolation: &IsolationPaths,
) -> Result<RunningServer> {
    let root = state.settings.path().parent().context("settings path has no parent")?;
    let config = boss_client_auth::ClientApiConfig::load_from(
        state
            .settings
            .get_string(boss_engine_runtime::settings::CLIENT_API_LISTEN_SETTING)
            .as_deref(),
        root,
        |key| std::env::var_os(key),
    )?
    .isolate_for_fixture(isolation.is_test_fixture, isolation.scoped_path("client-api-tls"));
    let path = isolation
        .scoped_path("grpc.sock")
        .unwrap_or_else(|| socket.with_file_name("engine.grpc.sock"));
    let auth = boss_client_auth::ClientAuthStore::open((*state.work_db).clone())?;
    let classifier = state.clone();
    let classify = Arc::new(move |pid| match classifier.classify_peer(Some(pid)) {
        PeerClass::Worker { .. } | PeerClass::Progression { .. } => LocalPeerClass::Worker,
        PeerClass::Coordinator | PeerClass::BackgroundCoordinator => LocalPeerClass::Coordinator,
        PeerClass::Other => LocalPeerClass::Operator,
    });
    let initial = snapshot(&state).await;
    let (status_tx, status_rx) = tokio::sync::watch::channel(initial);
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(path)
            .config(config)
            .fixture(isolation.is_test_fixture)
            .auth(auth)
            .flags(state.feature_flags.clone())
            .classify(classify)
            .status(status_rx)
            .coordinator(Arc::new(super::super::coordinator_chat::AppCoordinatorRuntime {
                state: state.clone(),
            }))
            .build(),
    )
    .await?;
    let session_id = state.allocate_session_id();
    let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel();
    let sink = Arc::new(SessionSink::new(closed_tx, state.metrics.clone()));
    state.topic_broker.register_session(&session_id, sink.clone()).await;
    let mut shutdown = server.subscribe_shutdown();
    let mut watchers = server.subscribe_status_watchers();
    let topics = [TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_WORK_PRODUCTS.to_owned()];
    boss_task_scope::spawn(async move {
        let mut subscribed = false;
        loop {
            let active = *watchers.borrow_and_update() > 0;
            if active && !subscribed {
                state.topic_broker.subscribe(&session_id, &topics).await;
                subscribed = true;
                publish_snapshot(&state, &status_tx).await;
            } else if !active && subscribed {
                state.topic_broker.unsubscribe(&session_id, &topics).await;
                subscribed = false;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = &mut closed_rx => break,
                changed = watchers.changed() => {
                    if changed.is_err() { break; }
                }
                next = sink.next_laned(), if subscribed => {
                    if next.is_none() { break; }
                    if *watchers.borrow() > 0 {
                        publish_snapshot(&state, &status_tx).await;
                    }
                }
            }
        }
        state.topic_broker.remove_session(&session_id).await;
    });
    Ok(server)
}

const SECONDARY_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

impl ServerState {
    /// Retry tmux teardown for any secondary `device:<id>` instances that were
    /// already detached by an earlier idle reap whose `kill_session_verified`
    /// failed. Drops an entry if the instance has since been re-ensured.
    async fn retry_pending_secondary_teardown(self: &Arc<Self>) -> usize {
        let pending: Vec<String> = self
            .coordinator
            .pending_secondary_teardown
            .lock()
            .expect("pending_secondary_teardown lock")
            .iter()
            .cloned()
            .collect();
        let mut completed = 0usize;
        for instance_id in pending {
            let Ok(parsed) = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(&instance_id) else {
                self.coordinator
                    .pending_secondary_teardown
                    .lock()
                    .expect("pending_secondary_teardown lock")
                    .remove(&instance_id);
                continue;
            };
            let lock = self.coordinator_instance_lock(&instance_id);
            let _guard = lock.lock().await;
            if self.live_coordinator_chat_service_for_instance(&instance_id).is_some() {
                self.coordinator
                    .pending_secondary_teardown
                    .lock()
                    .expect("pending_secondary_teardown lock")
                    .remove(&instance_id);
                continue;
            }
            match self.stop_coordinator_instance_locked(&parsed, &instance_id).await {
                Ok(()) => {
                    self.coordinator
                        .pending_secondary_teardown
                        .lock()
                        .expect("pending_secondary_teardown lock")
                        .remove(&instance_id);
                    tracing::info!(
                        instance_id,
                        "completed deferred tmux teardown for idle secondary coordinator instance"
                    );
                    completed += 1;
                }
                Err(error) => {
                    tracing::warn!(
                        instance_id,
                        %error,
                        "deferred tmux teardown for detached secondary coordinator instance still failing; will retry"
                    );
                }
            }
        }
        completed
    }

    /// One pass of the secondary `device:<id>` coordinator idle reaper.
    /// Does nothing and clears tracked windows whenever `client_api_limits` is
    /// disabled. Never touches `main`.
    pub(super) async fn sweep_secondary_coordinator_idle(self: &Arc<Self>, now: Instant) -> usize {
        let mut reaped = self.retry_pending_secondary_teardown().await;
        let Some(limits) = boss_client_grpc::limits::ClientApiLimits::for_flags(&self.feature_flags) else {
            self.coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .clear();
            return reaped;
        };
        let live_secondary: Vec<(String, boss_engine_coordinator_chat::ChatService)> = self
            .list_coordinator_instances()
            .into_iter()
            .filter(|summary| summary.instance_id != MAIN_COORDINATOR_INSTANCE_ID && summary.has_live_chat)
            .filter_map(|summary| {
                self.live_coordinator_chat_service_for_instance(&summary.instance_id)
                    .map(|service| (summary.instance_id, service))
            })
            .collect();
        let live_ids: std::collections::BTreeSet<String> = live_secondary.iter().map(|(id, _)| id.clone()).collect();
        self.coordinator
            .secondary_idle_tracker
            .lock()
            .expect("secondary_idle_tracker lock")
            .retain_live(&live_ids);

        for (instance_id, service) in live_secondary {
            let observed_generation_id = service.generation_id().to_owned();
            let Ok(snapshot) = service.activity_snapshot().await else {
                continue;
            };
            let observed_marker = (snapshot.last_wire_seq, snapshot.last_intent_seq);
            let due = self
                .coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .observe(
                    &instance_id,
                    &observed_generation_id,
                    snapshot.is_quiescent(),
                    observed_marker,
                    now,
                    limits.secondary_coordinator_idle_timeout,
                );
            if !due {
                continue;
            }
            let Ok(parsed) = boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId::parse(&instance_id) else {
                continue;
            };
            let lock = self.coordinator_instance_lock(&instance_id);
            let _guard = lock.lock().await;
            if !self
                .feature_flags
                .is_enabled(boss_feature_flags::CLIENT_API_LIMITS_FLAG)
            {
                self.coordinator
                    .secondary_idle_tracker
                    .lock()
                    .expect("secondary_idle_tracker lock")
                    .clear();
                return reaped;
            }
            let Some(current) = self.live_coordinator_chat_service_for_instance(&instance_id) else {
                self.coordinator
                    .secondary_idle_tracker
                    .lock()
                    .expect("secondary_idle_tracker lock")
                    .remove(&instance_id);
                continue;
            };
            let current_generation_id = current.generation_id().to_owned();
            let Ok(current_snapshot) = current.activity_snapshot().await else {
                continue;
            };
            let current_marker = (current_snapshot.last_wire_seq, current_snapshot.last_intent_seq);
            if current_generation_id != observed_generation_id || current_marker != observed_marker {
                let _ = self
                    .coordinator
                    .secondary_idle_tracker
                    .lock()
                    .expect("secondary_idle_tracker lock")
                    .observe(
                        &instance_id,
                        &current_generation_id,
                        current_snapshot.is_quiescent(),
                        current_marker,
                        now,
                        limits.secondary_coordinator_idle_timeout,
                    );
                continue;
            }
            // Preflight fallible DB lookup and tmux availability before
            // freezing or detaching the live ChatService, so a transient
            // failure leaves the instance running and eligible for the next sweep.
            if let Err(error) = self.work_db.coordinator_tmux_record_for_instance(&instance_id) {
                tracing::warn!(instance_id, %error, "failed to look up idle secondary coordinator record; will retry");
                continue;
            }
            if let Err(error) = self.preflight_tmux() {
                tracing::warn!(instance_id, %error, "tmux unavailable while reaping idle secondary coordinator; will retry");
                continue;
            }
            match current.freeze_if_quiescent().await {
                Ok(Ok(())) => match self.stop_coordinator_instance_locked(&parsed, &instance_id).await {
                    Ok(()) => {
                        self.coordinator
                            .secondary_idle_tracker
                            .lock()
                            .expect("secondary_idle_tracker lock")
                            .remove(&instance_id);
                        self.coordinator
                            .pending_secondary_teardown
                            .lock()
                            .expect("pending_secondary_teardown lock")
                            .remove(&instance_id);
                        tracing::info!(
                            instance_id,
                            idle_timeout_secs = limits.secondary_coordinator_idle_timeout.as_secs(),
                            "reaped idle secondary coordinator instance"
                        );
                        reaped += 1;
                    }
                    Err(error) => {
                        // stop_coordinator_instance_locked detaches the chat service
                        // before killing tmux, so unfreeze() would be a no-op here.
                        // Keep the instance in pending_secondary_teardown so future
                        // sweeps retry tmux kill until it succeeds or is re-ensured.
                        self.coordinator
                            .secondary_idle_tracker
                            .lock()
                            .expect("secondary_idle_tracker lock")
                            .remove(&instance_id);
                        self.coordinator
                            .pending_secondary_teardown
                            .lock()
                            .expect("pending_secondary_teardown lock")
                            .insert(instance_id.clone());
                        tracing::warn!(
                            instance_id,
                            %error,
                            "failed to kill tmux for detached idle secondary coordinator instance; queued for retry"
                        );
                    }
                },
                Ok(Err(_)) => {
                    self.coordinator
                        .secondary_idle_tracker
                        .lock()
                        .expect("secondary_idle_tracker lock")
                        .remove(&instance_id);
                }
                Err(_) => {}
            }
        }
        reaped
    }

    pub(super) fn spawn_secondary_coordinator_idle_reaper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        boss_event_bus::spawn_supervised("secondary_coordinator_idle_reaper", move || {
            let weak_state = weak_state.clone();
            async move {
                let mut interval = tokio::time::interval(SECONDARY_IDLE_SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let Some(state) = weak_state.upgrade() else {
                        return;
                    };
                    let _ = state.sweep_secondary_coordinator_idle(Instant::now()).await;
                }
            }
        })
    }
}

async fn publish_snapshot(state: &Arc<ServerState>, status_tx: &tokio::sync::watch::Sender<EngineStatus>) {
    let next = snapshot(state).await;
    status_tx.send_if_modified(|current| {
        if *current == next {
            return false;
        }
        *current = next;
        true
    });
}

async fn snapshot(state: &Arc<ServerState>) -> EngineStatus {
    let (post_start, health_unavailable) = match state.read_post_start_streaks().await {
        Ok(snapshot) => (snapshot, false),
        Err(error) => {
            tracing::warn!(%error, "client status health details unavailable");
            (Vec::new(), true)
        }
    };
    let report = build_engine_health_report_with_post_start(state, &post_start);
    let mut messages: Vec<_> = report.issues.iter().map(|issue| issue.title.clone()).collect();
    if health_unavailable {
        messages.push("Engine health details unavailable".to_owned());
    }
    let work_db = state.work_db.clone();
    let products = match tokio::task::spawn_blocking(move || work_db.list_products()).await {
        Ok(Ok(products)) => products
            .into_iter()
            .map(|product| ProductSummary {
                product_id: product.id,
                name: product.name,
            })
            .collect(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "client status product list unavailable");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%error, "client status product list task failed");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
    };
    EngineStatus {
        health: if messages.is_empty() {
            EngineHealth::Healthy
        } else {
            EngineHealth::Degraded
        } as i32,
        health_message: messages.join("; "),
        dispatch_paused: report.dispatch_paused,
        products,
        engine_version: report.engine_version,
    }
}

#[cfg(test)]
mod secondary_idle_sweep_tests {
    use super::*;
    use crate::app::tests::test_server_state;
    use boss_engine_coordinator_chat::{
        ChatService, ConnectionStatus, CredentialRedactor, GenerationStore, HostEndpoint, ServiceConfig, ServiceTuning,
    };
    use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
    use boss_engine_runtime::tmux_preflight::TmuxPreflight;
    use boss_protocol::CoordinatorBackend;
    use boss_work_db::{CoordinatorDriver, CoordinatorSpawnTarget};
    use std::os::unix::fs::PermissionsExt;

    async fn start_live_service(dir: &Path, name: &str) -> (ChatService, Arc<MockHost>) {
        let root = dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).ok();
        let generation = GenerationStore::new(root.join("chat")).create().unwrap();
        let host = Arc::new(MockHost::start(
            generation.dir(),
            generation.wire_path(),
            session_established_records("sess-idle"),
            true,
        ));
        let service = ChatService::start(ServiceConfig {
            endpoint: HostEndpoint {
                socket_path: host.socket_path.clone(),
                peer_pid: std::process::id() as i32,
            },
            generation,
            redactor: CredentialRedactor::none(),
            tuning: ServiceTuning::default(),
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut status = service.status();
            loop {
                if matches!(*status.borrow_and_update(), ConnectionStatus::Live) {
                    break;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .expect("MockHost-backed ChatService must reach Live");
        (service, host)
    }

    fn install_fake_tmux(state: &ServerState, script_path: &Path, body: &str) {
        std::fs::write(script_path, body).unwrap();
        std::fs::set_permissions(script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        *state.tmux.preflight.write().unwrap() = TmuxPreflight::ReadyUnknown {
            program: script_path.to_path_buf(),
        };
    }

    fn record_secondary_tmux(state: &ServerState, instance_id: &str, session_name: &str, spawn_token: &str) {
        state
            .work_db
            .record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                CoordinatorSpawnTarget {
                    instance_id,
                    session_name,
                    spawn_token,
                },
                ("claude-sonnet-4", None),
                (CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (None, None, None),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn flag_off_clears_tracker_and_never_reaps() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let (service, _host) = start_live_service(dir.path(), "secondary").await;
        let instance_id = "device:flag-off";
        state.set_live_coordinator_chat_service_for_instance(instance_id, Some(service.clone()));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);
        assert_eq!(
            state
                .coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .tracked_count(),
            1
        );

        state
            .feature_flags
            .set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, false)
            .unwrap();
        assert_eq!(state.sweep_secondary_coordinator_idle(now + timeout * 2).await, 0);
        assert_eq!(
            state
                .coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .tracked_count(),
            0
        );
        assert!(state.live_coordinator_chat_service_for_instance(instance_id).is_some());
    }

    #[tokio::test]
    async fn main_is_never_tracked_or_reaped_and_non_quiescent_secondary_is_skipped() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let (main_service, _main_host) = start_live_service(dir.path(), "main").await;
        state.set_live_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID, Some(main_service));

        let secondary_id = "device:busy";
        let (secondary_service, secondary_host) = start_live_service(dir.path(), "secondary").await;
        secondary_host.set_auto_reply(false);
        secondary_service
            .send_operator_accepted("keep busy".into(), "cm-busy".into(), vec![], "busy".into())
            .await
            .unwrap();
        secondary_host.wait_for_prompt_count(1).await;
        let snap = secondary_service.activity_snapshot().await.unwrap();
        assert!(!snap.is_quiescent(), "secondary must have an active turn");
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(secondary_service));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);
        assert_eq!(state.sweep_secondary_coordinator_idle(now + timeout * 2).await, 0);
        assert_eq!(
            state
                .coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .tracked_count(),
            0
        );
        assert!(
            state
                .live_coordinator_chat_service_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
                .is_some()
        );
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_some());
    }

    #[tokio::test]
    async fn stale_generation_in_tracker_does_not_reap_replacement_generation() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:replaced";
        let (old_service, _old_host) = start_live_service(dir.path(), "old-gen").await;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(old_service.clone()));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);

        let (new_service, _new_host) = start_live_service(dir.path(), "new-gen").await;
        assert_ne!(old_service.generation_id(), new_service.generation_id());
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(new_service.clone()));

        assert_eq!(state.sweep_secondary_coordinator_idle(now + timeout * 2).await, 0);
        let live = state
            .live_coordinator_chat_service_for_instance(secondary_id)
            .expect("replacement generation must remain live");
        assert_eq!(live.generation_id(), new_service.generation_id());
    }

    #[tokio::test]
    async fn quiescent_secondary_past_idle_timeout_is_reaped() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:reap-me";
        let (service, _host) = start_live_service(dir.path(), "reap-me").await;
        assert!(service.activity_snapshot().await.unwrap().is_quiescent());
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(service));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);
        assert_eq!(
            state
                .sweep_secondary_coordinator_idle(now + timeout + Duration::from_secs(1))
                .await,
            1
        );
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_none());
        assert_eq!(
            state
                .coordinator
                .secondary_idle_tracker
                .lock()
                .expect("secondary_idle_tracker lock")
                .tracked_count(),
            0
        );
    }

    #[tokio::test]
    async fn failed_tmux_kill_queues_pending_teardown_and_retries_next_sweep() {
        let (state, dir) = test_server_state();
        let marker = dir.path().join("kill-failed-once");
        let script = format!(
            "#!/bin/sh\n\
if [ ! -f \"{marker}\" ]; then\n\
  echo fail > \"{marker}\"\n\
  echo \"transient tmux error\" >&2\n\
  exit 1\n\
fi\n\
echo \"can't find session\" >&2\n\
exit 1\n",
            marker = marker.display()
        );
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), &script);
        let secondary_id = "device:retry-kill";
        record_secondary_tmux(&state, secondary_id, "boss-coordinator-dev_retry", "tok-retry");
        let (service, _host) = start_live_service(dir.path(), "retry-kill").await;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(service));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);
        // First reap detaches the service, fails tmux kill, and queues retry.
        assert_eq!(state.sweep_secondary_coordinator_idle(now + timeout * 2).await, 0);
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_none());
        assert!(
            state
                .coordinator
                .pending_secondary_teardown
                .lock()
                .expect("pending_secondary_teardown lock")
                .contains(secondary_id)
        );
        // Subsequent sweep retries the detached instance and completes teardown.
        assert_eq!(state.sweep_secondary_coordinator_idle(now + timeout * 3).await, 1);
        assert!(
            !state
                .coordinator
                .pending_secondary_teardown
                .lock()
                .expect("pending_secondary_teardown lock")
                .contains(secondary_id)
        );
    }

    #[tokio::test]
    async fn pending_teardown_is_dropped_when_instance_is_reensured() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:reensured";
        state
            .coordinator
            .pending_secondary_teardown
            .lock()
            .expect("pending_secondary_teardown lock")
            .insert(secondary_id.to_owned());
        let (new_service, _host) = start_live_service(dir.path(), "reensured").await;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(new_service));
        assert!(
            state
                .coordinator
                .pending_secondary_teardown
                .lock()
                .expect("pending_secondary_teardown lock")
                .contains(secondary_id),
            "test-only setter must leave pending teardown in place so the sweep retry guard is what drops it"
        );

        assert_eq!(state.sweep_secondary_coordinator_idle(Instant::now()).await, 0);
        assert!(
            !state
                .coordinator
                .pending_secondary_teardown
                .lock()
                .expect("pending_secondary_teardown lock")
                .contains(secondary_id)
        );
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_some());
    }

    async fn wait_until_sweep_blocks_on_lock() {
        // `observe()` plus `activity_snapshot()` run before the instance lock.
        // Yield long enough for the spawned sweep to reach `lock.lock()`.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    async fn due_sweep_while_holding_lock<F, Fut>(
        state: Arc<ServerState>,
        instance_id: &str,
        now: Instant,
        timeout: Duration,
        mutate: F,
    ) -> usize
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        assert_eq!(state.sweep_secondary_coordinator_idle(now).await, 0);
        let lock = state.coordinator_instance_lock(instance_id);
        let guard = lock.lock().await;
        let sweep = {
            let state = state.clone();
            tokio::spawn(async move { state.sweep_secondary_coordinator_idle(now + timeout * 2).await })
        };
        wait_until_sweep_blocks_on_lock().await;
        mutate().await;
        drop(guard);
        sweep.await.expect("due sweep blocked on the instance lock must finish")
    }

    #[tokio::test]
    async fn under_lock_flag_off_does_not_reap() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:under-lock-flag";
        let (service, _host) = start_live_service(dir.path(), "under-lock-flag").await;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(service));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        let flags = state.feature_flags.clone();
        let reaped = due_sweep_while_holding_lock(state.clone(), secondary_id, now, timeout, || async {
            flags.set(boss_feature_flags::CLIENT_API_LIMITS_FLAG, false).unwrap();
        })
        .await;
        assert_eq!(reaped, 0);
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_some());
    }

    #[tokio::test]
    async fn under_lock_generation_replace_does_not_reap() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:under-lock-gen";
        let (old_service, _old_host) = start_live_service(dir.path(), "under-lock-old").await;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(old_service.clone()));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        let (new_service, _new_host) = start_live_service(dir.path(), "under-lock-new").await;
        assert_ne!(old_service.generation_id(), new_service.generation_id());
        let reaped = due_sweep_while_holding_lock(state.clone(), secondary_id, now, timeout, || {
            let state = state.clone();
            let new_service = new_service.clone();
            async move {
                state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(new_service));
            }
        })
        .await;
        assert_eq!(reaped, 0);
        let live = state
            .live_coordinator_chat_service_for_instance(secondary_id)
            .expect("replacement generation must remain live");
        assert_eq!(live.generation_id(), new_service.generation_id());
    }

    #[tokio::test]
    async fn under_lock_prompt_does_not_reap() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:under-lock-prompt";
        let (service, host) = start_live_service(dir.path(), "under-lock-prompt").await;
        host.set_auto_reply(false);
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(service.clone()));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        let reaped = due_sweep_while_holding_lock(state.clone(), secondary_id, now, timeout, || {
            let service = service.clone();
            async move {
                service
                    .send_operator_accepted("under lock".into(), "cm-under-lock".into(), vec![], "prompt".into())
                    .await
                    .unwrap();
            }
        })
        .await;
        assert_eq!(reaped, 0);
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_some());
    }

    #[tokio::test]
    async fn under_lock_busy_freeze_does_not_reap() {
        let (state, dir) = test_server_state();
        install_fake_tmux(&state, &dir.path().join("fake-tmux"), "#!/bin/sh\nexit 0\n");
        let secondary_id = "device:under-lock-busy";
        let (service, host) = start_live_service(dir.path(), "under-lock-busy").await;
        let observed = service.activity_snapshot().await.unwrap();
        let observed_wire = observed.last_wire_seq;
        let observed_intent = observed.last_intent_seq;
        state.set_live_coordinator_chat_service_for_instance(secondary_id, Some(service.clone()));

        let now = Instant::now();
        let timeout = boss_client_grpc::limits::ClientApiLimits::CALIBRATED.secondary_coordinator_idle_timeout;
        let reaped = due_sweep_while_holding_lock(state.clone(), secondary_id, now, timeout, || {
            let service = service.clone();
            async move {
                drop(host);
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let snap = service.activity_snapshot().await.unwrap();
                        if !snap.is_quiescent()
                            && snap.last_wire_seq == observed_wire
                            && snap.last_intent_seq == observed_intent
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("host drop must make freeze_if_quiescent busy without advancing the activity marker");
            }
        })
        .await;
        assert_eq!(reaped, 0);
        assert!(state.live_coordinator_chat_service_for_instance(secondary_id).is_some());
    }
}
