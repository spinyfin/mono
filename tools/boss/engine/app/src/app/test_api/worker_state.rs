//! Access to worker fixture controls without exposing the private server state.

use super::TestServer;
use crate::app::probes::{InFlightProbe, PendingProbe};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, RwLock};

impl TestServer {
    /// Fixture-only forwarder of the production `delivery_tmux_override` operation. Shipped
    /// binaries must not call this.
    pub fn delivery_tmux_override(&self) -> &RwLock<Option<boss_tmux::Tmux>> {
        &self.inner.pane.delivery_tmux_override
    }

    /// Fixture-only forwarder of the production `tmux_preflight` operation. Shipped binaries must
    /// not call this.
    pub fn tmux_preflight(&self) -> &RwLock<boss_engine_runtime::tmux_preflight::TmuxPreflight> {
        &self.inner.tmux.preflight
    }

    /// Fixture-only forwarder of the production `has_deferred_native_boundary` operation. Shipped
    /// binaries must not call this.
    pub fn has_deferred_native_boundary(&self, run: &str) -> bool {
        self.inner.deferred_native_boundaries.lock().unwrap().contains_key(run)
    }

    /// Fixture-only forwarder of the production `has_app_session` operation. Shipped binaries must
    /// not call this.
    pub async fn has_app_session(&self) -> bool {
        self.inner.app_session.lock().await.is_some()
    }

    /// Fixture-only forwarder of the production `viewer_reattach_retry_scheduled` operation.
    /// Shipped binaries must not call this.
    pub fn viewer_reattach_retry_scheduled(&self) -> bool {
        self.inner
            .pane
            .viewer_reattach_retry_scheduled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Fixture-only forwarder of the production `viewer_reattach_retry_attempt` operation. Shipped
    /// binaries must not call this.
    pub fn viewer_reattach_retry_attempt(&self) -> u32 {
        self.inner
            .pane
            .viewer_reattach_retry_attempt
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Fixture-only forwarder of the production `advance_viewer_reattach_epoch` operation. Shipped
    /// binaries must not call this.
    pub fn advance_viewer_reattach_epoch(&self) {
        self.inner
            .pane
            .viewer_reattach_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Fixture-only forwarder of the production `pending_probes_snapshot` operation. Shipped
    /// binaries must not call this.
    pub fn pending_probes_snapshot(&self) -> HashMap<String, VecDeque<PendingProbe>> {
        self.inner.pane.pending_probes.lock().unwrap().clone()
    }

    /// Fixture-only forwarder of the production `in_flight_probes_snapshot` operation. Shipped
    /// binaries must not call this.
    pub fn in_flight_probes_snapshot(&self) -> HashMap<String, InFlightProbe> {
        self.inner.pane.in_flight_probes.lock().unwrap().clone()
    }

    /// Fixture-only forwarder of the production `probe_queuer` operation. Shipped binaries must not
    /// call this.
    pub fn probe_queuer(&self) -> Arc<dyn boss_engine_completion::ProbeQueuer> {
        let queuer = Arc::new(crate::app::probes::ServerStateProbeQueuer::default());
        queuer.set_server_state(Arc::downgrade(&self.inner));
        queuer
    }
}
