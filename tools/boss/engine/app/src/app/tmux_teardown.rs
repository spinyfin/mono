//! Token-verified teardown for local tmux workers.
//!
//! Session identity must be present and verified before signalling a worker.
//! Missing identity and unreadable state fail closed, including historical
//! app-hosted rows held for rollback or drain.
//!
//! There is no lower-level "kill by session name" reachable from here, or
//! from anywhere else in this crate: [`boss_tmux::Tmux::kill_session_verified`]
//! is the only teardown entry point `boss-tmux` exposes publicly, and it
//! requires the expected token as an argument — a `kill-session` on a name
//! alone is rejected at that API boundary, not by convention here. A token
//! mismatch means the session that currently answers to this name is not
//! the one this row's teardown owns — most likely because the original
//! session was already destroyed and its name recycled onto a different
//! execution — so this function refuses to signal or kill it and leaves
//! the identity columns in place for the leaked-session sweep
//! (`boss_engine_runtime::husk_pane_sweep`) to reconcile.

use boss_tmux::{KillSessionError, KillSessionOutcome, Tmux};

use super::*;
use boss_work_db::TmuxIdentity;

mod grok;
#[cfg(test)]
pub(crate) use boss_engine_driver::grok::GROK_TEARDOWN_USAGE_UNAVAILABLE_REASON;
#[cfg(test)]
pub(crate) use grok::GROK_TEARDOWN_INGEST_FAILED_REASON;

/// `WorkerPaneReleaser` implementation backed by a `Weak<ServerState>`.
/// Late-bound via `set_server_state` to break the ownership cycle:
/// ServerState owns the completion handler, which owns the releaser,
/// which calls back into ServerState.
#[derive(Default)]
pub(super) struct ServerStatePaneReleaser {
    server: std::sync::OnceLock<Weak<ServerState>>,
}

impl ServerStatePaneReleaser {
    pub(super) fn set_server_state(&self, weak: Weak<ServerState>) {
        let _ = self.server.set(weak);
    }
}

#[async_trait]
impl WorkerPaneReleaser for ServerStatePaneReleaser {
    async fn release_pane(&self, run_id: &str) -> PaneReleaseOutcome {
        let Some(weak) = self.server.get() else {
            tracing::warn!(run_id, "pane releaser called before server state was bound");
            // No server bound: nothing could be reaped. Treat as
            // "no live worker" so the caller does not free a lease on
            // the strength of a release that never happened.
            return PaneReleaseOutcome::NoLiveWorker;
        };
        let Some(server) = weak.upgrade() else {
            tracing::debug!(run_id, "pane releaser: server state already dropped");
            return PaneReleaseOutcome::NoLiveWorker;
        };
        server.release_worker_pane(run_id).await
    }

    async fn forget_persona_name(&self, run_id: &str) {
        if let Some(server) = self.server.get().and_then(Weak::upgrade) {
            server.live_worker_states.forget_persona_name(run_id);
            server.broadcast_live_worker_states().await;
        }
    }

    async fn release_proven_dead_remote_pane(&self, run_id: &str) -> PaneReleaseOutcome {
        let Some(server) = self.server.get().and_then(Weak::upgrade) else {
            return PaneReleaseOutcome::NoLiveWorker;
        };
        server
            .release_worker_pane_with_teardown_policy(run_id, true, false)
            .await
    }
}

/// Mirrors the private `BOSS_SPAWN_TOKEN_ENV` constant [`boss_engine_runtime::spawn_flow`]
/// and [`boss_engine_runtime::tmux_adoption`] each redeclare for their own authoritative
/// read — see `tmux_adoption`'s module doc for why this crate does not
/// share one constant across these reads.
const TMUX_SPAWN_TOKEN_ENV: &str = "BOSS_SPAWN_TOKEN";

/// What [`ServerState::reap_tmux_worker`] did for one execution's teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TmuxTeardownOutcome {
    /// The session's live token matched (or the session was already gone),
    /// owned processes exited, the session was destroyed, and the identity
    /// columns were cleared.
    Reaped,
    /// The session's live token did not match the durably-recorded one, or
    /// a `tmux` invocation failed outright. Refused to touch the session;
    /// the identity columns are left in place for a later pass to
    /// reconcile or retry.
    Refused,
}

impl ServerState {
    /// Verify local process ownership before signalling the worker and
    /// destroying its session. Missing identity always refuses teardown.
    pub(super) async fn reap_tmux_worker(&self, execution_id: &str) -> TmuxTeardownOutcome {
        let identity = match self.work_db.tmux_identity_for_execution(execution_id) {
            Ok(Some(identity)) => identity,
            Ok(None) => {
                tracing::warn!(execution_id, "local teardown refused: no durable tmux identity");
                return TmuxTeardownOutcome::Refused;
            }
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: failed reading tmux identity; refusing local teardown",
                );
                return TmuxTeardownOutcome::Refused;
            }
        };
        #[cfg(test)]
        {
            let override_tmux = self.tmux_override.lock().unwrap().clone();
            if let Some(tmux) = override_tmux {
                return self.reap_tmux_worker_with(&tmux, execution_id, &identity).await;
            }
        }
        let socket_tmux = match Tmux::resolve(&self.tmux_socket_path) {
            Ok(tmux) => tmux,
            Err(err) => {
                tracing::error!(
                    execution_id,
                    session = %identity.session_name,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: tmux unresolvable; cannot verify or destroy the recorded session — \
                     leaving the identity columns for a retry",
                );
                return TmuxTeardownOutcome::Refused;
            }
        };
        let tmux = match self.tmux_for_run(&socket_tmux, &identity.server_label) {
            Ok(tmux) => tmux,
            Err(err) => {
                tracing::error!(
                    execution_id,
                    session = %identity.session_name,
                    server_label = %identity.server_label,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: could not build a handle for the recorded server; leaving the \
                     identity columns for a retry",
                );
                return TmuxTeardownOutcome::Refused;
            }
        };
        self.reap_tmux_worker_with(&tmux, execution_id, &identity).await
    }

    /// Test-only: install a stubbed [`Tmux`] that [`Self::reap_tmux_worker`]
    /// uses instead of resolving a real tmux binary. Lets a test exercise
    /// the caller-side wiring (`release_worker_pane`,
    /// `detach_untracked_worker_viewer`) end-to-end against a scripted
    /// `CommandRunner`, the same way [`Self::reap_tmux_worker_with`]'s own
    /// direct-call tests do.
    #[cfg(test)]
    pub(crate) fn set_tmux_override_for_test(&self, tmux: Tmux) {
        *self.tmux_override.lock().unwrap() = Some(tmux);
    }

    /// [`Self::reap_tmux_worker`]'s dependency-injected body — split out so
    /// tests can drive it against a stubbed [`Tmux`] without a real tmux
    /// binary on the test host, mirroring [`boss_engine_runtime::tmux_adoption`]'s
    /// `FakeTmuxServer` pattern. `pub(super)` (not private) so
    /// `app::tests::tmux_teardown` can call it directly.
    pub(super) async fn reap_tmux_worker_with(
        &self,
        tmux: &Tmux,
        execution_id: &str,
        identity: &TmuxIdentity,
    ) -> TmuxTeardownOutcome {
        match tmux
            .show_environment(&identity.session_name, TMUX_SPAWN_TOKEN_ENV)
            .await
        {
            Ok(Some(actual)) if actual == identity.spawn_token => {}
            Ok(Some(actual)) => {
                tracing::error!(
                    execution_id,
                    session = %identity.session_name,
                    expected = %identity.spawn_token,
                    actual,
                    "reap_tmux_worker: live session token does not match the durably-recorded one; \
                     refusing to signal or kill it — a leaked-session sweep must reconcile this",
                );
                self.dispatch_events
                    .emit(
                        boss_dispatch_events::DispatchEvent::new(
                            boss_dispatch_events::Stage::TmuxTokenMismatch,
                            boss_dispatch_events::Outcome::Error,
                            execution_id,
                        )
                        .with_details(serde_json::json!({
                            "tmux_session_name": identity.session_name,
                            "operation": "teardown_preflight",
                        })),
                    )
                    .await;
                return TmuxTeardownOutcome::Refused;
            }
            Ok(None) => {
                // Already gone (or never carried a Boss token at all). Record
                // this as a `SessionMissing` observation — the same kind
                // `pane_delivery::tmux_pane_confirmed_dead` and the
                // stale-worker sweep persist for the identical physical
                // situation — so an absent pane is always recorded
                // distinguishably rather than left blank just because this
                // was the path that happened to notice it first. Nothing to
                // signal or kill — fall straight through to clearing our own
                // bookkeeping.
                boss_engine_runtime::tmux_adoption::persist_observed_pane_state(
                    &self.work_db,
                    execution_id,
                    &identity.spawn_token,
                    &identity.session_name,
                    &boss_engine_runtime::tmux_adoption::TmuxIdentityObservation {
                        adoption_state: boss_protocol::TmuxAdoptionState::SessionMissing,
                        pane_dead: None,
                        pane_dead_status: None,
                        window_activity_epoch_secs: None,
                        current_command: None,
                    },
                );
                let pending_usage_persist = self
                    .capture_grok_cost_if_present(execution_id, &identity.session_name)
                    .await;
                let outcome = match reap_worker_process_tree(
                    tmux,
                    &identity.spawn_token,
                    &self.execution_workspace(execution_id),
                )
                .await
                {
                    Ok(_) => self.finish_tmux_reap(execution_id, identity),
                    Err(err) => {
                        self.retain_identity_after_cleanup_failure(execution_id, &err);
                        TmuxTeardownOutcome::Refused
                    }
                };
                if let Some(handle) = pending_usage_persist {
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(50), handle).await;
                }
                return outcome;
            }
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    session = %identity.session_name,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: show-environment failed; leaving the session and identity columns \
                     alone for a retry",
                );
                return TmuxTeardownOutcome::Refused;
            }
        }

        // Verified match: this is the only place a genuine normal-exit
        // teardown observes `#{pane_dead}`/`#{pane_dead_status}` before the
        // session is destroyed below — persist it now so completion (not
        // just the stale-worker sweep's cadence over still-`Working` slots)
        // leaves the run row's observation columns populated. Uses the
        // narrow probe (not `observe_tmux_identity`, which also reads
        // `#{window_activity}`/`#{pane_current_command}` for the sweep's
        // staleness classification this call has no use for): every extra
        // tmux subprocess here widens the window between the verified token
        // match above and `kill_session_verified`'s own re-check below.
        let observation =
            match boss_engine_runtime::tmux_adoption::observe_pane_dead_state(tmux, &identity.session_name).await {
                Ok(observation) => observation,
                Err(err) => {
                    tracing::debug!(
                        execution_id,
                        session = %identity.session_name,
                        error = %format!("{err:#}"),
                        "reap_tmux_worker: pane-dead probe failed; proceeding with the reap without an observation",
                    );
                    boss_engine_runtime::tmux_adoption::TmuxIdentityObservation {
                        adoption_state: boss_protocol::TmuxAdoptionState::ProbeUnavailable,
                        pane_dead: None,
                        pane_dead_status: None,
                        window_activity_epoch_secs: None,
                        current_command: None,
                    }
                }
            };
        boss_engine_runtime::tmux_adoption::persist_observed_pane_state(
            &self.work_db,
            execution_id,
            &identity.spawn_token,
            &identity.session_name,
            &observation,
        );

        let pending_usage_persist = if observation.pane_dead == Some(true) {
            self.capture_grok_cost_if_present(execution_id, &identity.session_name)
                .await
        } else {
            self.settle_grok_turn_before_reap(tmux, execution_id, &identity.session_name)
                .await
        };

        // The shared tmux teardown waits for token-owned processes, including
        // detached children, before clearing identity or releasing the lease.

        let outcome = match tmux
            .kill_session_verified_in(
                &identity.session_name,
                &identity.spawn_token,
                &self.execution_workspace(execution_id),
            )
            .await
        {
            Ok(KillSessionOutcome::Killed | KillSessionOutcome::Absent) => {
                self.finish_tmux_reap(execution_id, identity)
            }
            Err(KillSessionError::TokenMismatch {
                session,
                expected,
                actual,
            }) => {
                tracing::error!(
                    execution_id,
                    session,
                    expected,
                    actual,
                    "reap_tmux_worker: session token changed between verification and kill; refusing to \
                     kill it",
                );
                self.dispatch_events
                    .emit(
                        boss_dispatch_events::DispatchEvent::new(
                            boss_dispatch_events::Stage::TmuxTokenMismatch,
                            boss_dispatch_events::Outcome::Error,
                            execution_id,
                        )
                        .with_details(serde_json::json!({
                            "tmux_session_name": session,
                            "operation": "teardown_kill",
                        })),
                    )
                    .await;
                TmuxTeardownOutcome::Refused
            }
            Err(KillSessionError::Tmux(err)) => {
                tracing::warn!(
                    execution_id,
                    session = %identity.session_name,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: kill-session failed; leaving the identity columns for a retry",
                );
                self.retain_identity_after_cleanup_failure(execution_id, &err);
                TmuxTeardownOutcome::Refused
            }
        };
        if let Some(handle) = pending_usage_persist {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), handle).await;
        }
        outcome
    }

    fn execution_workspace(&self, execution_id: &str) -> String {
        self.work_db
            .get_execution(execution_id)
            .ok()
            .and_then(|execution| execution.workspace_path)
            .unwrap_or_default()
    }

    fn retain_identity_after_cleanup_failure(&self, execution_id: &str, err: &anyhow::Error) {
        tracing::error!(execution_id, %err, "detached worker cleanup failed; retaining identity");
        if let Ok(execution) = self.work_db.get_execution(execution_id) {
            boss_engine_runtime::workspace_lease_release::raise_attention(
                &self.work_db,
                &execution,
                boss_engine_runtime::workspace_lease_release::LEASE_UNRELEASED_ATTENTION_KIND,
                "Workspace recovery needs process cleanup",
                &format!(
                    "Detached worker cleanup failed: {err:#}. Inspect the named processes on the owning host, then retry recovery. The workspace remains protected."
                ),
            );
        }
    }

    fn finish_tmux_reap(&self, execution_id: &str, identity: &TmuxIdentity) -> TmuxTeardownOutcome {
        // Process ownership is gone even if clearing the durable identity
        // fails and teardown must retry. This also covers direct orphan reaps.
        self.worker_registry.forget_run_pids(execution_id);
        match self
            .work_db
            .clear_tmux_identity_for_execution(execution_id, &identity.spawn_token)
        {
            Ok(true) => {
                tracing::info!(
                    execution_id,
                    session = %identity.session_name,
                    "reap_tmux_worker: session reaped and identity columns cleared",
                );
                TmuxTeardownOutcome::Reaped
            }
            Ok(false) => {
                tracing::debug!(
                    execution_id,
                    "reap_tmux_worker: identity columns already cleared (idempotent)",
                );
                TmuxTeardownOutcome::Reaped
            }
            Err(err) => {
                // The session itself may already be dead/destroyed, but the
                // identity columns still claim a live tmux identity — a
                // future teardown call must retry the clear, so this must
                // NOT report `Reaped` (whose contract is "and the identity
                // columns were cleared").
                tracing::warn!(
                    execution_id,
                    error = %format!("{err:#}"),
                    "reap_tmux_worker: failed clearing tmux identity columns",
                );
                TmuxTeardownOutcome::Refused
            }
        }
    }
}
