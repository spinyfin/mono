//! Shared cancellation state for blocking admission transports.
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    cancelled: bool,
    pgid: Option<u32>,
}

#[derive(Clone, Default)]
pub(crate) struct CancelHandle(Arc<Mutex<State>>);

impl CancelHandle {
    pub(crate) fn on_spawn(&self, pid: u32) {
        let mut state = self.0.lock().unwrap();
        if state.cancelled {
            boss_command_runner::kill_process_group(pid);
        }
        state.pgid = Some(pid);
    }

    pub(crate) fn before_reap(&self) {
        self.0.lock().unwrap().pgid = None;
    }

    pub(crate) fn guard(&self) -> CancelGuard {
        CancelGuard(self.clone())
    }
}

// Dropping the async caller kills the group even during startup. The blocking
// transport invalidates the handle before reaping its child.
pub(crate) struct CancelGuard(CancelHandle);
impl Drop for CancelGuard {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().unwrap();
        state.cancelled = true;
        if let Some(pid) = state.pgid {
            boss_command_runner::kill_process_group(pid);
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
