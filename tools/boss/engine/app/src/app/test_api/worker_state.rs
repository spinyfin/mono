//! Access to worker fixture controls without exposing the private server state.

use super::TestServer;
use crate::app::probes::{InFlightProbe, PendingProbe};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

impl TestServer {
    pub fn delivery_tmux_override(&self) -> &RwLock<Option<boss_tmux::Tmux>> {
        &self.inner.pane.delivery_tmux_override
    }

    pub fn tmux_preflight(&self) -> &RwLock<boss_engine_runtime::tmux_preflight::TmuxPreflight> {
        &self.inner.tmux.preflight
    }

    pub fn has_deferred_native_boundary(&self, run: &str) -> bool {
        self.inner.deferred_native_boundaries.lock().unwrap().contains_key(run)
    }

    pub async fn has_app_session(&self) -> bool {
        self.inner.app_session.lock().await.is_some()
    }

    pub fn viewer_reattach_retry_scheduled(&self) -> bool {
        self.inner
            .pane
            .viewer_reattach_retry_scheduled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn viewer_reattach_retry_attempt(&self) -> u32 {
        self.inner
            .pane
            .viewer_reattach_retry_attempt
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn advance_viewer_reattach_epoch(&self) {
        self.inner
            .pane
            .viewer_reattach_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn pending_probes_snapshot(&self) -> HashMap<String, VecDeque<PendingProbe>> {
        self.inner.pane.pending_probes.lock().unwrap().clone()
    }

    pub fn in_flight_probes_snapshot(&self) -> HashMap<String, InFlightProbe> {
        self.inner.pane.in_flight_probes.lock().unwrap().clone()
    }

    pub fn probe_queuer(&self) -> Arc<dyn boss_engine_completion::ProbeQueuer> {
        let queuer = Arc::new(crate::app::probes::ServerStateProbeQueuer::default());
        queuer.set_server_state(Arc::downgrade(&self.inner));
        queuer
    }
}
