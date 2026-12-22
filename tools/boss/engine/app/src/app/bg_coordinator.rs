use super::*;
use boss_engine_runtime::bg_coordinator::{
    BgCoordinatorObserver, BgRunningSession, Supervisor, environment::Paths, lifecycle::Host,
};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;

#[derive(Default)]
pub(super) struct BackgroundSlot {
    pub health_error: Option<String>,
    pub supervisor: Option<(tokio::sync::watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    pub paths: Option<Paths>,
    pub running_session: Option<BgRunningSession>,
    pub wake: Option<Arc<tokio::sync::Notify>>,
}

struct Observer(std::sync::Weak<ServerState>);

impl BgCoordinatorObserver for Observer {
    fn trust_root(&self, pid: Option<libc::pid_t>) {
        if let Some(state) = self.0.upgrade() {
            state.set_bg_coordinator_pid(pid);
        }
    }
    fn bind(&self, binding: Option<GatekeeperBinding>) {
        if let Some(state) = self.0.upgrade() {
            let changed = {
                let current = state
                    .background
                    .bg_coordinator_event
                    .lock()
                    .expect("background event mutex poisoned");
                current.as_ref().map(|b| (&b.event_id, &b.spawn_token))
                    != binding.as_ref().map(|b| (&b.event_id, &b.spawn_token))
            };
            state.bind_gatekeeper_event(binding);
            if changed {
                tokio::spawn(async move {
                    state.broadcast_engine_pool_config().await;
                });
            }
        }
    }
    fn unbind(&self, event_id: &str) {
        if let Some(state) = self.0.upgrade() {
            let changed = {
                let mut active = state
                    .background
                    .bg_coordinator_event
                    .lock()
                    .expect("background event mutex poisoned");
                if active.as_ref().is_some_and(|binding| binding.event_id == event_id) {
                    *active = None;
                    true
                } else {
                    false
                }
            };
            if changed {
                tokio::spawn(async move {
                    state.broadcast_engine_pool_config().await;
                });
            }
        }
    }
    fn health(&self, failure: Option<String>) {
        if let Some(state) = self.0.upgrade() {
            let changed = {
                let mut slot = state
                    .background
                    .bg_coordinator
                    .lock()
                    .expect("background slot mutex poisoned");
                let changed = slot.health_error != failure;
                slot.health_error = failure;
                changed
            };
            if changed {
                tokio::spawn(async move {
                    state.broadcast_engine_health().await;
                });
            }
        }
    }
    fn running_session(&self, session: Option<BgRunningSession>) {
        if let Some(state) = self.0.upgrade() {
            let changed = {
                let mut slot = state
                    .background
                    .bg_coordinator
                    .lock()
                    .expect("background slot mutex poisoned");
                let changed = slot.running_session != session;
                slot.running_session = session;
                changed
            };
            if changed {
                tokio::spawn(async move {
                    state.broadcast_engine_pool_config().await;
                });
            }
        }
    }
}

impl ServerState {
    /// Single derivation of the background coordinator's directory layout,
    /// shared between host startup and transcript usage capture so both always
    /// agree on the exact working directory.
    pub(super) fn resolve_bg_coordinator_paths(&self, socket: Option<&Path>) -> Option<Paths> {
        let isolation = socket.map(|path| isolation::IsolationPaths::derive(&path.to_string_lossy()));
        let root = isolation
            .as_ref()
            .and_then(|paths| paths.state_root.as_deref())
            .or_else(|| self.work_db.path().parent())?;
        Some(Paths::under(root))
    }

    pub(super) async fn start_bg_coordinator(
        self: &Arc<Self>,
        socket: &Path,
        overrides: Option<BgCoordinatorOverrides>,
    ) -> anyhow::Result<()> {
        self.work_db.set_bg_coordinator_available(false)?;
        let paths = self
            .resolve_bg_coordinator_paths(Some(socket))
            .context("background coordinator requires a state directory")?;
        self.background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .paths = Some(paths.clone());
        let overrides = overrides.unwrap_or_default();
        let mut chat = overrides.chat.unwrap_or_default();
        let flags = self.feature_flags.clone();
        chat.service_tuning.cancellation_gate = boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
            flags.is_enabled(boss_feature_flags::COORDINATOR_TURN_CANCELLATION_FLAG)
        });
        let wake = Arc::new(tokio::sync::Notify::new());
        let host = Host::builder()
            .db(self.work_db.clone())
            .tmux(self.resolve_tmux()?)
            .paths(paths)
            .engine_socket(socket.to_path_buf())
            .observer(Arc::new(Observer(Arc::downgrade(self))))
            .settings(self.settings.clone())
            .model(
                self.settings
                    .get_string(boss_engine_runtime::settings::BG_COORDINATOR_MODEL_SETTING)
                    .expect("registered model setting"),
            )
            .effort(
                self.settings
                    .get_string(boss_engine_runtime::settings::BG_COORDINATOR_EFFORT_SETTING)
                    .expect("registered effort setting"),
            )
            .chat(chat)
            .build();
        if let Err(error) = host.register_survivor().await {
            tracing::warn!(?error, "background session registration needs supervisor recovery");
        }
        let supervisor = boss_engine_runtime::bg_coordinator::spawn_bg_coordinator_supervisor(
            Supervisor::builder()
                .host(host)
                .feature_flags(self.feature_flags.clone())
                .publisher(self.publisher.clone())
                .design_docs(self.design_docs.clone())
                .maybe_retry_initial(overrides.retry_initial)
                .wake(wake.clone())
                .maybe_poll_interval(overrides.poll_interval)
                .maybe_sweep_interval(overrides.sweep_interval)
                .maybe_queued_deadline_secs(overrides.queued_deadline_secs)
                .maybe_queue_bound_secs(overrides.queue_bound_secs)
                .maybe_evaluation_deadline_secs(overrides.evaluation_deadline_secs)
                .maybe_pause_overdue_promotion(overrides.pause_overdue_promotion)
                .build(),
        );
        let mut slot = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned");
        slot.supervisor = Some(supervisor);
        slot.wake = Some(wake);
        Ok(())
    }

    pub(super) fn wake_bg_coordinator(&self) {
        if let Some(wake) = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .wake
            .clone()
        {
            wake.notify_one();
        }
    }

    pub(super) async fn shutdown_bg_coordinator(&self) {
        let supervisor = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .supervisor
            .take();
        if let Some((stop, task)) = supervisor {
            let _ = stop.send(true);
            let _ = task.await;
        }
    }

    pub(super) fn bg_coordinator_health_issue(&self) -> Option<boss_protocol::EngineHealthIssue> {
        let slot = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned");
        slot.health_error
            .as_ref()
            .map(|error| boss_protocol::EngineHealthIssue {
                kind: "bg_coordinator_unhealthy".into(),
                severity: "warning".into(),
                title: "Background coordinator unavailable".into(),
                body: error.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn background_registration_and_health_do_not_attach_interactive_chat() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let interactive = state.current_boss_pid();
        let observer = Observer(Arc::downgrade(&state));
        observer.trust_root(Some(std::process::id() as i32));
        observer.bind(Some(GatekeeperBinding {
            event_id: "event".into(),
            spawn_token: "background".into(),
        }));
        observer.unbind("another-event");
        assert!(state.background.bg_coordinator_event.lock().unwrap().is_some());
        observer.unbind("event");
        assert!(state.background.bg_coordinator_event.lock().unwrap().is_none());
        observer.health(Some(
            "Worker questions pass directly to you while recovery is unavailable. \
             Attempt 1 failed; next retry in 30s (2026-12-07 04:45:00 UTC). \
             Last error: adapter unavailable"
                .into(),
        ));
        let issue = state.bg_coordinator_health_issue().unwrap();
        assert_eq!(issue.kind, "bg_coordinator_unhealthy");
        assert!(issue.body.contains("next retry in 30s"), "{}", issue.body);
        assert!(!issue.body.contains("five failed attempts"), "{}", issue.body);
        assert!(state.live_coordinator_chat_service().is_none());
        assert_eq!(state.current_boss_pid(), interactive);
        observer.health(None);
        assert!(state.bg_coordinator_health_issue().is_none());
    }
}
