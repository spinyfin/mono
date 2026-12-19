//! Peer identity stays with the app connection boundary.
use super::trust::PeerClass;
pub(super) use boss_rpc_session_queue::session_end::SessionEndReason;

/// Short trust-tier name for connect and disconnect log lines.
pub(super) fn peer_tier(peer_class: &PeerClass) -> &'static str {
    match peer_class {
        PeerClass::Worker { .. } => "worker",
        PeerClass::Progression { .. } => "progression",
        PeerClass::BackgroundCoordinator => "background_coordinator",
        PeerClass::Coordinator => "coordinator",
        PeerClass::Other => "other",
    }
}

/// The peer's process name (`boss`, `Boss`, `bossctl`, …), looked up once per
/// connection so a connection burst names its source. `None` when the peer
/// has no local pid or has already exited.
pub(super) fn peer_process_name(pid: Option<libc::pid_t>) -> Option<String> {
    let pid = pid?;
    process_name(pid)
}

#[cfg(target_os = "macos")]
fn process_name(pid: libc::pid_t) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `proc_name` writes at most `buf.len()` bytes into `buf` and
    // returns how many it wrote (0 on failure).
    let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).ok().filter(|&len| len > 0)?;
    Some(String::from_utf8_lossy(&buf[..len.min(buf.len())]).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn process_name(pid: libc::pid_t) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim_end();
    (!comm.is_empty()).then(|| comm.to_owned())
}

#[cfg(test)]
#[path = "session_end_tests.rs"]
mod tests;
