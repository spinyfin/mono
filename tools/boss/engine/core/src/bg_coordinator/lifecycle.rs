use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use boss_engine_coordinator_chat::{ChatService, CredentialRedactor, HostEndpoint};
use boss_tmux::{DisplayField, KillSessionError, NewSession, Tmux};
use boss_work_db::bg_coordinator::BgCoordinatorRecord;

use super::{BgCoordinatorObserver, BgRunningSession, environment};
use crate::coordinator_tmux::chat_backend::{self, ChatLaunchContext};
use crate::settings::{BG_COORDINATOR_EFFORT_SETTING, BG_COORDINATOR_MODEL_SETTING, SettingsStore};
use crate::work::{CoordinatorTmuxRecord, WorkDb};

pub const SESSION: &str = "boss-bg-coordinator";

#[derive(bon::Builder)]
pub struct Host {
    pub db: Arc<WorkDb>,
    pub tmux: Tmux,
    pub paths: environment::Paths,
    pub engine_socket: std::path::PathBuf,
    pub observer: Arc<dyn BgCoordinatorObserver>,
    /// Read at each launch, so a flag change applies to the next session.
    pub feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    pub settings: Option<Arc<SettingsStore>>,
    #[builder(default = "opus".to_owned())]
    pub model: String,
    #[builder(default = "medium".to_owned())]
    pub effort: String,
    #[builder(default)]
    pub chat: ChatLaunchContext,
}

pub struct Session {
    pub record: BgCoordinatorRecord,
    pub service: ChatService,
}

impl Host {
    pub fn desired_model(&self) -> String {
        self.settings
            .as_ref()
            .and_then(|store| store.get_string(BG_COORDINATOR_MODEL_SETTING))
            .unwrap_or_else(|| self.model.clone())
    }

    pub fn desired_effort(&self) -> String {
        self.desired_effort_with_source().0
    }

    pub fn desired_effort_with_source(&self) -> (String, &'static str) {
        if let Some(overridden) = self
            .settings
            .as_ref()
            .and_then(|store| store.get_string_override(BG_COORDINATOR_EFFORT_SETTING))
        {
            (overridden, "coordinator_setting")
        } else {
            let effort = self
                .settings
                .as_ref()
                .and_then(|store| store.get_string(BG_COORDINATOR_EFFORT_SETTING))
                .unwrap_or_else(|| self.effort.clone());
            (effort, "coordinator_default")
        }
    }

    pub fn session_matches_desired_config(&self, record: &BgCoordinatorRecord) -> bool {
        record.model == self.desired_model() && record.effort.as_deref() == Some(self.desired_effort().as_str())
    }
    pub fn context(&self, token: &str) -> ChatLaunchContext {
        let db = self.db.clone();
        let spawn_token = token.to_owned();
        let mut ctx = self.chat.clone();
        ctx.host_socket_path_override = Some(self.paths.host_socket.clone());
        ctx.generation_store_root_override = Some(self.paths.generations.clone());
        ctx.redactor_override = Some(CredentialRedactor::new(token));
        ctx.service_tuning.deny_permissions = true;
        ctx.service_tuning.stale_prompt_filter = Some(boss_engine_coordinator_chat::service::StalePromptFilter::new(
            move |prompt| {
                if let Some(id) = super::dispatcher::prompt_withdrawal_event_id(prompt.text()) {
                    return !db.get_gatekeeper_event(id).ok().flatten().is_some_and(|event| {
                        event.disposition == Some(boss_protocol::GatekeeperDisposition::QuestionWithdrawn)
                    });
                }
                super::dispatcher::prompt_event_id(prompt.text()).is_none_or(|id| {
                    !db.get_gatekeeper_event(id).ok().flatten().is_some_and(|event| {
                        event.state == boss_protocol::GatekeeperEventState::Evaluating
                            && event.coordinator_spawn_token.as_deref() == Some(&spawn_token)
                    })
                })
            },
        ));
        ctx
    }

    pub async fn preflight(&self) -> Result<()> {
        chat_backend::run_preflight(Some(&self.chat)).await?;
        Ok(())
    }

    /// Refresh ancestry before the RPC accept loop can serve a surviving
    /// agent. ACP reconnection may take longer and runs in the supervisor.
    pub async fn register_survivor(&self) -> Result<Option<BgCoordinatorRecord>> {
        let Some(record) = self.db.bg_coordinator_record()? else {
            return Ok(None);
        };
        if !record.is_active() {
            return Ok(None);
        }
        let Some(token) = self.tmux.show_environment(SESSION, "BOSS_SPAWN_TOKEN").await? else {
            return Ok(None);
        };
        ensure!(
            token == record.spawn_token,
            "background tmux generation does not match durable identity"
        );
        let pid = self.pid().await?;
        self.observer.trust_root(Some(pid));
        let events = self.db.active_bg_coordinator_events()?;
        let active = events.iter().find(|event| {
            event.state == boss_protocol::GatekeeperEventState::Evaluating
                && event.coordinator_spawn_token.as_deref() == Some(&record.spawn_token)
        });
        self.observer
            .bind(active.map(|event| boss_work_db::gatekeeper_guard::GatekeeperBinding {
                event_id: event.id.clone(),
                spawn_token: record.spawn_token.clone(),
            }));
        Ok(Some(record))
    }

    /// Verify both the tmux generation and kernel host peer before trust is
    /// restored. Adoption never sends session/new or repeats an active prompt.
    pub async fn adopt(&self) -> Result<Option<Session>> {
        let Some(record) = self.register_survivor().await? else {
            return Ok(None);
        };
        ensure!(
            self.tmux.display_message(SESSION, DisplayField::PaneDead).await?.trim() == "0",
            "background pane is dead"
        );
        let interactive_shape = CoordinatorTmuxRecord::builder()
            .session_name(SESSION)
            .spawn_token(&record.spawn_token)
            .spawn_state("created")
            .model(&record.model)
            .chat_generation_id(&record.generation_id)
            .backend(boss_protocol::CoordinatorBackend::Chat)
            .build();
        let service = chat_backend::adopt_chat_session(
            &self.db,
            &self.tmux,
            &interactive_shape,
            &self.paths.directory,
            Some(&self.context(&record.spawn_token)),
        )
        .await?;
        self.observer.running_session(Some(BgRunningSession {
            spawn_token: record.spawn_token.clone(),
            model: record.model.clone(),
            effort: record.effort.clone(),
        }));
        Ok(Some(Session { record, service }))
    }

    pub async fn launch(&self) -> Result<Session> {
        let model = self.desired_model();
        let (effort, effort_source) = self.desired_effort_with_source();
        let settings = environment::provision(&self.paths, &effort)?;
        let preflight = chat_backend::run_preflight(Some(&self.chat)).await?;
        chat_backend::ensure_private_socket_dir(&self.paths.host_socket)?;
        if let Some(previous) = self.db.bg_coordinator_record()? {
            // Recovery can reach launch without a live Session to retire. Stop
            // its writer and capture the preserved journal before pruning it.
            // Flush must precede create_generation: retention can remove the
            // previous journal, and historically the husk-pane sweep killed
            // this session about every two minutes before a Claude transcript
            // existed (fixed in #4376 by spawn-token ownership).
            if let Some(token) = self.tmux.show_environment(SESSION, "BOSS_SPAWN_TOKEN").await? {
                self.tmux.kill_session_verified(SESSION, &token).await?;
            }
            crate::coordinator_usage::acp::persist_retired(&self.db, &self.paths.generations, &previous).await?;
        }
        let generation = chat_backend::create_generation(self.paths.generations.clone())?;
        let mut record = BgCoordinatorRecord::builder()
            .spawn_token(crate::engine_control::generate_token())
            .generation_id(generation.id())
            .model(&model)
            .effort(&effort)
            .effort_source(effort_source)
            .started_at(boss_engine_utils::epoch_time::now_epoch_secs())
            .build();
        // Persist intent before tmux creation so an interrupted setup can be
        // identified and safely killed on the next pass.
        self.db.save_bg_coordinator_record(&record)?;
        crate::coordinator_usage::acp::write_owner(generation.dir(), &record)?;
        let mut environment = BTreeMap::from([
            ("BOSS_SPAWN_TOKEN".into(), record.spawn_token.clone()),
            ("BOSS_SOCKET_PATH".into(), self.engine_socket.display().to_string()),
            (
                boss_worker_processes::SINGLE_REGISTRATION_ENV.into(),
                if self
                    .feature_flags
                    .is_enabled(boss_engine_driver::flags::WORKER_SHELL_SINGLE_REGISTRATION.name)
                {
                    "1"
                } else {
                    "0"
                }
                .into(),
            ),
        ]);
        if let Ok(bin) = std::env::var("BOSS_BIN_DIR") {
            environment.insert("BOSS_BIN_DIR".into(), bin.clone());
            environment.insert("BOSS_BIN".into(), format!("{bin}/boss"));
        }
        crate::tmux_session_options::prepare_server(&self.tmux).await?;
        // A token-mismatched survivor cannot be adopted; tear it down verified
        // before creating the replacement session with the same fixed name.
        if let Some(stale) = self.tmux.show_environment(SESSION, "BOSS_SPAWN_TOKEN").await? {
            self.tmux.kill_session_verified(SESSION, &stale).await?;
        }
        self.tmux
            .new_session(&NewSession {
                name: SESSION.into(),
                environment,
                working_directory: self.paths.directory.clone(),
                command: chat_backend::build_agent_host_launch_command(
                    &preflight,
                    &self.paths.host_socket,
                    &generation.wire_path(),
                ),
            })
            .await?;
        self.tmux
            .set_option(SESSION, "@boss_spawn_token", &record.spawn_token)
            .await?;
        crate::tmux_session_options::apply(&self.tmux, SESSION).await?;
        let pid = self.pid().await?;
        self.observer.trust_root(Some(pid));
        let endpoint = HostEndpoint {
            socket_path: self.paths.host_socket.clone(),
            peer_pid: pid,
        };
        chat_backend::initialize_acp_session(
            &endpoint,
            &self.paths.directory,
            &model,
            Some(&settings),
            self.chat.setup_timeout,
        )
        .await?;
        std::fs::write(generation.dir().join("setup-complete"), b"background\n")?;
        record.pane_id = Some(self.tmux.display_message(SESSION, DisplayField::PaneId).await?);
        self.db.save_bg_coordinator_record(&record)?;
        let tuning = self.context(&record.spawn_token).service_tuning;
        let service = chat_backend::start_and_wait_for_service(
            generation,
            endpoint,
            CredentialRedactor::new(&record.spawn_token),
            tuning,
            self.chat.service_live_timeout,
        )
        .await?;
        self.observer.running_session(Some(BgRunningSession {
            spawn_token: record.spawn_token.clone(),
            model: record.model.clone(),
            effort: record.effort.clone(),
        }));
        Ok(Session { record, service })
    }

    pub async fn check(&self, session: &Session) -> Result<()> {
        ensure!(
            self.tmux
                .show_environment(SESSION, "BOSS_SPAWN_TOKEN")
                .await?
                .as_deref()
                == Some(&session.record.spawn_token),
            "background session disappeared or changed identity"
        );
        ensure!(
            self.tmux.display_message(SESSION, DisplayField::PaneDead).await?.trim() == "0",
            "background pane is dead"
        );
        match chat_backend::inspect_chat_health(&session.service).await {
            chat_backend::ChatHealth::Healthy => Ok(()),
            chat_backend::ChatHealth::Unhealthy { reason, .. } => bail!("{reason}"),
        }
    }

    pub async fn retire(&self, session: Option<Session>) -> Result<()> {
        // Revoke RPC authority, PID trust root, and durable spawn-token
        // ownership before cancelling or replacing the process, even if
        // teardown later errors.
        self.observer.bind(None);
        self.observer.trust_root(None);
        self.observer.running_session(None);
        if let Some(session) = session {
            session.service.shutdown().await;
        }
        let retired = self
            .db
            .retire_bg_coordinator_record(boss_engine_utils::epoch_time::now_epoch_secs())?;
        if let Some(record) = retired {
            match self.tmux.kill_session_verified(SESSION, &record.spawn_token).await {
                Ok(_) => {}
                Err(KillSessionError::TokenMismatch { actual, .. }) => {
                    self.tmux.kill_session_verified(SESSION, &actual).await?;
                }
                Err(error) => return Err(error.into()),
            }
            // The host is stopped: persist its final journal before a replacement
            // generation can trigger retention. Failure leaves the journal for retry.
            crate::coordinator_usage::acp::persist_retired(&self.db, &self.paths.generations, &record).await?;
        } else if let Some(actual) = self.tmux.show_environment(SESSION, "BOSS_SPAWN_TOKEN").await? {
            self.tmux.kill_session_verified(SESSION, &actual).await?;
        }
        Ok(())
    }

    async fn pid(&self) -> Result<libc::pid_t> {
        let pid = self
            .tmux
            .display_message(SESSION, DisplayField::PanePid)
            .await?
            .trim()
            .parse::<libc::pid_t>()
            .context("invalid background pane PID")?;
        ensure!(pid > 0, "background pane PID must be positive");
        Ok(pid)
    }
}
