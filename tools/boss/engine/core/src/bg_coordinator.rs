//! Engine-owned, unattended gatekeeper session. No interactive chat topic.
pub mod dispatcher;
pub mod environment;
pub mod lifecycle;
pub mod prompt;
mod supervisor;
#[cfg(test)]
mod tests;

use boss_work_db::gatekeeper_guard::GatekeeperBinding;
pub use supervisor::{Supervisor, spawn_bg_coordinator_supervisor};

/// App integration keeps authentication roots out of worker-controlled data.
pub trait BgCoordinatorObserver: Send + Sync {
    fn trust_root(&self, pid: Option<libc::pid_t>);
    fn bind(&self, binding: Option<GatekeeperBinding>);
    fn unbind(&self, event_id: &str);
    fn health(&self, failure: Option<String>);
}
