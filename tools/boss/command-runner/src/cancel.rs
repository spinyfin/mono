//! Shared cancellation state for blocking process-group transports.
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    cancelled: bool,
    pgid: Option<u32>,
}

/// Shared cancellation state between an async caller and a blocking transport
/// running a child in its own process group.
#[derive(Clone, Default)]
pub struct CancelHandle(Arc<Mutex<State>>);

impl CancelHandle {
    /// Record the spawned process-group root PID, killing it immediately if
    /// the caller's [`CancelGuard`] was already dropped during startup.
    pub fn on_spawn(&self, pid: u32) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            crate::kill_process_group(pid);
        }
        state.pgid = Some(pid);
    }

    /// Clear the recorded group before the blocking transport reaps the child
    /// so a concurrent or later [`CancelGuard`] drop cannot signal a reused PID.
    pub fn before_reap(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).pgid = None;
    }

    /// Create a guard whose [`Drop`] kills the recorded process group unless
    /// [`Self::before_reap`] has already invalidated it.
    pub fn guard(&self) -> CancelGuard {
        CancelGuard(self.clone())
    }
}

/// Dropping the async caller kills the group even during startup. The blocking
/// transport invalidates the handle via [`CancelHandle::before_reap`] before
/// reaping its child.
pub struct CancelGuard(CancelHandle);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        state.cancelled = true;
        if let Some(pid) = state.pgid {
            crate::kill_process_group(pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn before_reap_invalidates_guard_without_killing_recorded_group() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let handle = CancelHandle::default();
        let guard = handle.guard();
        handle.on_spawn(child.id());
        assert_eq!(handle.0.lock().unwrap().pgid, Some(child.id()));
        handle.before_reap();
        assert_eq!(handle.0.lock().unwrap().pgid, None);
        drop(guard);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let status = child.try_wait().unwrap();
        let _ = child.kill();
        child.wait().unwrap();
        assert!(status.is_none(), "invalidated guard killed the recorded group");
    }
}
