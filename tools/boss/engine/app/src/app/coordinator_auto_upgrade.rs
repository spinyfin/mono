//! Automatic idle coordinator upgrades for the native chat backend.
//!
//! When a newer `claude` or `claude-agent-acp` binary is installed, the engine
//! tracks whether the chat coordinator has been continuously idle for
//! [`COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD`] (15 minutes). Only when every
//! idle condition holds — including an explicit `has_draft == Some(false)`
//! report from the registered app session — does the engine trigger at most
//! one automatic upgrade per pending version per idle window, reusing
//! [`super::sessions::CoordinatorReset`] with `require_fresh_handoff = true`.

use super::*;
use boss_engine_coordinator_chat::ChatActivitySnapshot;
use boss_engine_runtime::settings::COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING;
use boss_protocol::{CoordinatorBackend, CoordinatorChatConnectionPhase};

/// How long the coordinator must remain continuously idle before an automatic
/// upgrade is triggered.
pub(super) const COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD: Duration = Duration::from_secs(15 * 60);

/// Pending upgrade pair for the currently running coordinator session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PendingCoordinatorUpgrade {
    /// `(running_claude_version, installed_claude_version)` when a newer
    /// `claude` binary is installed.
    pub(super) claude: Option<(String, String)>,
    /// `(running_adapter_version, installed_adapter_version)` when a newer
    /// `claude-agent-acp` binary is installed.
    pub(super) adapter: Option<(String, String)>,
}

impl PendingCoordinatorUpgrade {
    pub(super) fn is_pending(&self) -> bool {
        self.claude.is_some() || self.adapter.is_some()
    }

    pub(super) fn version_key(&self) -> (Option<String>, Option<String>) {
        (
            self.claude.as_ref().map(|(_, to)| to.clone()),
            self.adapter.as_ref().map(|(_, to)| to.clone()),
        )
    }

    /// One-line system notice appended to the new coordinator chat session
    /// after a successful automatic idle upgrade.
    pub(super) fn success_notice(&self) -> String {
        match (&self.claude, &self.adapter) {
            (Some((c_from, c_to)), Some((a_from, a_to))) => format!(
                "Coordinator upgraded automatically while idle (Claude Code {c_from} to {c_to}, ACP adapter {a_from} to {a_to})."
            ),
            (Some((c_from, c_to)), None) => {
                format!("Coordinator upgraded automatically from {c_from} to {c_to} while idle.")
            }
            (None, Some((a_from, a_to))) => {
                format!("Coordinator ACP adapter upgraded automatically from {a_from} to {a_to} while idle.")
            }
            (None, None) => "Coordinator upgraded automatically while idle.".to_owned(),
        }
    }
}

/// Snapshot of every input consulted by [`CoordinatorIdleTracker::evaluate`].
#[derive(bon::Builder)]
pub(super) struct IdleInputs<'a> {
    pub(super) spawn_token: &'a str,
    pub(super) setting_enabled: bool,
    pub(super) backend: CoordinatorBackend,
    pub(super) pending: &'a PendingCoordinatorUpgrade,
    pub(super) activity: Option<&'a ChatActivitySnapshot>,
    pub(super) has_draft: Option<bool>,
    pub(super) reset_in_flight: bool,
}

/// Tracks continuous coordinator idleness and enforces at most one automatic
/// upgrade attempt per pending version per idle window.
#[derive(Debug, Default)]
pub(super) struct CoordinatorIdleTracker {
    spawn_token: Option<String>,
    idle_since: Option<Instant>,
    attempted_in_window: Option<(Option<String>, Option<String>)>,
}

impl CoordinatorIdleTracker {
    /// Clears the current idle window and per-window attempt marker when user
    /// or session activity is observed (e.g., composer draft typed or app
    /// disconnected).
    pub(super) fn note_activity(&mut self) {
        self.idle_since = None;
        self.attempted_in_window = None;
    }

    /// Evaluates whether an automatic idle upgrade should fire now.
    pub(super) fn evaluate(&mut self, inputs: &IdleInputs<'_>, now: Instant, threshold: Duration) -> bool {
        if self.spawn_token.as_deref() != Some(inputs.spawn_token) {
            self.spawn_token = Some(inputs.spawn_token.to_owned());
            self.idle_since = None;
            self.attempted_in_window = None;
        }
        // Do not clear `attempted_in_window` while a reset is already in
        // flight, so an in-progress auto-upgrade cannot reset its own
        // per-window attempt guard on a concurrent supervisor tick.
        if inputs.reset_in_flight {
            return false;
        }
        let is_idle = inputs.pending.is_pending()
            && inputs.setting_enabled
            && inputs.backend == CoordinatorBackend::Chat
            && inputs.has_draft == Some(false)
            && inputs.activity.is_some_and(|snap| {
                snap.is_live
                    && snap.phase == CoordinatorChatConnectionPhase::Idle
                    && snap.has_session
                    && !snap.has_active_turn
                    && snap.queued_prompts == 0
                    && snap.running_subagents == 0
            });
        if !is_idle {
            self.idle_since = None;
            self.attempted_in_window = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        if now.saturating_duration_since(since) < threshold {
            return false;
        }
        let key = inputs.pending.version_key();
        if self.attempted_in_window.as_ref() == Some(&key) {
            return false;
        }
        self.attempted_in_window = Some(key);
        true
    }
}

impl ServerState {
    /// Clears stored composer draft state (called on app disconnect and
    /// re-registration) and resets the idle window.
    pub(super) fn clear_coordinator_draft_state(&self) {
        *self
            .coordinator_has_draft
            .lock()
            .expect("coordinator draft state mutex poisoned") = None;
        self.note_coordinator_idle_activity();
    }

    /// Latest composer draft state reported by the registered app session, or
    /// `None` if unreported or the app is disconnected.
    pub(super) fn coordinator_has_draft(&self) -> Option<bool> {
        *self
            .coordinator_has_draft
            .lock()
            .expect("coordinator draft state mutex poisoned")
    }

    /// Resets the coordinator idle window on observed activity.
    pub(super) fn note_coordinator_idle_activity(&self) {
        self.coordinator_idle_tracker
            .lock()
            .expect("coordinator idle tracker mutex poisoned")
            .note_activity();
    }
}

/// App-only handler for [`FrontendRequest::ReportCoordinatorDraftState`].
pub(super) async fn handle_report_coordinator_draft_state(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        session_id,
        ..
    } = ctx;
    let FrontendRequest::ReportCoordinatorDraftState { has_draft } = req else {
        unreachable!()
    };
    if !super::coordinator_chat::is_app_session(&server_state, &session_id).await {
        tracing::warn!(
            session_id = %session_id,
            "report_coordinator_draft_state ignored: not the registered app session",
        );
        return;
    }
    *server_state
        .coordinator_has_draft
        .lock()
        .expect("coordinator draft state mutex poisoned") = Some(has_draft);
    if has_draft {
        server_state.note_coordinator_idle_activity();
    }
}

/// Evaluates whether the coordinator is eligible for an automatic idle upgrade
/// at `now` under `threshold`.
pub(super) async fn evaluate_idle_auto_upgrade_at(
    server_state: &Arc<ServerState>,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    let setting_enabled = server_state
        .settings
        .is_enabled(COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING);
    let activity = match server_state.live_coordinator_chat_service() {
        Some(service) => service.activity_snapshot().await.ok(),
        None => None,
    };
    let has_draft = server_state.coordinator_has_draft();
    let reset_in_flight = server_state.coordinator_reset_in_flight.load(Ordering::Acquire);
    server_state
        .coordinator_idle_tracker
        .lock()
        .expect("coordinator idle tracker mutex poisoned")
        .evaluate(
            &IdleInputs {
                spawn_token: &record.spawn_token,
                setting_enabled,
                backend: record.backend,
                pending,
                activity: activity.as_ref(),
                has_draft,
                reset_in_flight,
            },
            now,
            threshold,
        )
}

/// Called from the coordinator supervisor's healthy pass. Evaluates idle
/// eligibility and spawns a detached auto-upgrade reset when due.
pub(super) async fn maybe_trigger_idle_auto_upgrade(
    server_state: &Arc<ServerState>,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &PendingCoordinatorUpgrade,
) {
    if !evaluate_idle_auto_upgrade_at(
        server_state,
        record,
        pending,
        Instant::now(),
        COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
    )
    .await
    {
        return;
    }
    let working_directory = match server_state.coordinator_session_directory() {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator auto-upgrade skipped: session directory unavailable",
            );
            return;
        }
    };
    let state = server_state.clone();
    let tmux = tmux.clone();
    let spawn_token = record.spawn_token.clone();
    let notice = pending.success_notice();
    tracing::info!(
        spawn_token = %spawn_token,
        claude = ?pending.claude,
        adapter = ?pending.adapter,
        "coordinator idle threshold reached; starting automatic upgrade",
    );
    boss_task_scope::spawn(async move {
        super::sessions::run_auto_upgrade_reset(state, tmux, working_directory, spawn_token, notice).await;
    });
}

/// Testable synchronous-await entrypoint that evaluates idleness at `now` with
/// `threshold` and, if due, runs the auto-upgrade reset to completion.
#[cfg(test)]
pub(super) async fn run_idle_auto_upgrade_if_due(
    server_state: &Arc<ServerState>,
    tmux: &boss_tmux::Tmux,
    record: &boss_work_db::CoordinatorTmuxRecord,
    pending: &PendingCoordinatorUpgrade,
    now: Instant,
    threshold: Duration,
) -> bool {
    if !evaluate_idle_auto_upgrade_at(server_state, record, pending, now, threshold).await {
        return false;
    }
    let working_directory = server_state
        .coordinator_session_directory()
        .expect("coordinator session directory");
    super::sessions::run_auto_upgrade_reset(
        server_state.clone(),
        tmux.clone(),
        working_directory,
        record.spawn_token.clone(),
        pending.success_notice(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_activity() -> ChatActivitySnapshot {
        ChatActivitySnapshot {
            is_live: true,
            phase: CoordinatorChatConnectionPhase::Idle,
            has_session: true,
            has_active_turn: false,
            queued_prompts: 0,
            running_subagents: 0,
            agent_version: Some("0.110.0-boss.1".to_owned()),
        }
    }

    fn claude_upgrade() -> PendingCoordinatorUpgrade {
        PendingCoordinatorUpgrade {
            claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
            adapter: None,
        }
    }

    #[test]
    fn idle_threshold_is_fifteen_minutes() {
        assert_eq!(COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD, Duration::from_secs(15 * 60));
    }

    #[test]
    fn triggers_only_after_continuous_idle_threshold_with_explicit_no_draft() {
        let mut tracker = CoordinatorIdleTracker::default();
        let t0 = Instant::now();
        let pending = claude_upgrade();
        let activity = idle_activity();
        let inputs = IdleInputs {
            spawn_token: "tok-1",
            setting_enabled: true,
            backend: CoordinatorBackend::Chat,
            pending: &pending,
            activity: Some(&activity),
            has_draft: Some(false),
            reset_in_flight: false,
        };

        assert!(!tracker.evaluate(&inputs, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD));
        assert!(!tracker.evaluate(
            &inputs,
            t0 + Duration::from_secs(15 * 60 - 1),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
        assert!(tracker.evaluate(
            &inputs,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
        // Second check in the same idle window for the same version must not re-fire.
        assert!(!tracker.evaluate(
            &inputs,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(10),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
    }

    #[test]
    fn gates_on_every_idle_precondition() {
        let t0 = Instant::now();
        let t_due = t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD;
        let pending = claude_upgrade();
        let base_activity = idle_activity();

        let cases = [
            (
                "setting disabled",
                false,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(base_activity.clone()),
                Some(false),
            ),
            (
                "no pending upgrade",
                true,
                CoordinatorBackend::Chat,
                PendingCoordinatorUpgrade::default(),
                Some(base_activity.clone()),
                Some(false),
            ),
            (
                "terminal backend",
                true,
                CoordinatorBackend::Terminal,
                pending.clone(),
                Some(base_activity.clone()),
                Some(false),
            ),
            (
                "draft unreported / app disconnected",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(base_activity.clone()),
                None,
            ),
            (
                "composer has draft",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(base_activity.clone()),
                Some(true),
            ),
            (
                "no live chat service",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                None,
                Some(false),
            ),
            (
                "service not live",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    is_live: false,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
            (
                "phase not idle",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    phase: CoordinatorChatConnectionPhase::Working,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
            (
                "no session",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    has_session: false,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
            (
                "active turn",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    has_active_turn: true,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
            (
                "queued prompts",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    queued_prompts: 1,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
            (
                "running subagents",
                true,
                CoordinatorBackend::Chat,
                pending.clone(),
                Some(ChatActivitySnapshot {
                    running_subagents: 1,
                    ..base_activity.clone()
                }),
                Some(false),
            ),
        ];

        for (label, setting_enabled, backend, pending, activity, has_draft) in cases {
            let mut tracker = CoordinatorIdleTracker::default();
            let inputs = IdleInputs {
                spawn_token: "tok-1",
                setting_enabled,
                backend,
                pending: &pending,
                activity: activity.as_ref(),
                has_draft,
                reset_in_flight: false,
            };
            assert!(
                !tracker.evaluate(&inputs, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD),
                "case {label} should not start idle"
            );
            assert!(
                !tracker.evaluate(&inputs, t_due, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD),
                "case {label} must not trigger"
            );
        }
    }

    #[test]
    fn retries_only_at_next_idle_window_or_on_newer_pending_version() {
        let mut tracker = CoordinatorIdleTracker::default();
        let t0 = Instant::now();
        let pending_v1 = claude_upgrade();
        let activity = idle_activity();
        let idle_v1 = IdleInputs {
            spawn_token: "tok-1",
            setting_enabled: true,
            backend: CoordinatorBackend::Chat,
            pending: &pending_v1,
            activity: Some(&activity),
            has_draft: Some(false),
            reset_in_flight: false,
        };

        assert!(!tracker.evaluate(&idle_v1, t0, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD));
        assert!(tracker.evaluate(
            &idle_v1,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
        // Concurrent reset_in_flight tick must NOT clear the per-window attempt guard.
        let in_flight = IdleInputs {
            reset_in_flight: true,
            ..idle_v1
        };
        assert!(!tracker.evaluate(
            &in_flight,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(5),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
        assert!(!tracker.evaluate(
            &idle_v1,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(10),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));

        // A newer pending version in the same idle window is allowed one attempt.
        let pending_v2 = PendingCoordinatorUpgrade {
            claude: Some(("2.1.300".to_owned(), "2.1.338".to_owned())),
            adapter: None,
        };
        let idle_v2 = IdleInputs {
            pending: &pending_v2,
            ..idle_v1
        };
        assert!(tracker.evaluate(
            &idle_v2,
            t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(20),
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));

        // Activity ends the window; a fresh full idle window allows retrying v2.
        let busy_t = t0 + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD + Duration::from_secs(30);
        let with_draft = IdleInputs {
            has_draft: Some(true),
            ..idle_v2
        };
        assert!(!tracker.evaluate(&with_draft, busy_t, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD));

        let next_start = busy_t + Duration::from_secs(5);
        assert!(!tracker.evaluate(&idle_v2, next_start, COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD));
        assert!(tracker.evaluate(
            &idle_v2,
            next_start + COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
            COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD,
        ));
    }

    #[test]
    fn success_notice_formats_claude_adapter_and_both() {
        assert_eq!(
            claude_upgrade().success_notice(),
            "Coordinator upgraded automatically from 2.1.300 to 2.1.337 while idle."
        );
        let adapter_only = PendingCoordinatorUpgrade {
            claude: None,
            adapter: Some(("0.110.0-boss.1".to_owned(), "0.110.0-boss.2".to_owned())),
        };
        assert_eq!(
            adapter_only.success_notice(),
            "Coordinator ACP adapter upgraded automatically from 0.110.0-boss.1 to 0.110.0-boss.2 while idle."
        );
        let both = PendingCoordinatorUpgrade {
            claude: Some(("2.1.300".to_owned(), "2.1.337".to_owned())),
            adapter: Some(("0.110.0-boss.1".to_owned(), "0.110.0-boss.2".to_owned())),
        };
        assert_eq!(
            both.success_notice(),
            "Coordinator upgraded automatically while idle (Claude Code 2.1.300 to 2.1.337, ACP adapter 0.110.0-boss.1 to 0.110.0-boss.2)."
        );
    }
}
