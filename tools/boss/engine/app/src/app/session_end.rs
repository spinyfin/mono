//! Why a frontend socket session ended, and who was on the other end.
//!
//! Every frontend client — the macOS app, each `boss` CLI invocation, probes —
//! logs one `frontend connected` line and one `frontend disconnected` line.
//! Both carry the peer's pid, process name and trust tier so a burst of
//! connections can be attributed to the client that caused it, and the
//! disconnect line names the reason so a reconnect storm can be told apart
//! from a slow consumer the engine evicted.

use super::trust::PeerClass;

/// The single reason a frontend session ended. The first reason recorded wins:
/// a write failure triggers the shutdown and the writer task's exit path then
/// triggers it again, and the log must name the cause rather than the echo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionEndReason {
    /// The peer closed its end cleanly (EOF on read).
    PeerClosed,
    /// The peer reset or aborted the socket while frames were unread.
    PeerReset,
    /// Reading the socket failed for another reason.
    ReadError,
    /// The engine evicted the session because its outbound queue was full.
    SlowConsumer,
    /// A socket write made no progress within the stuck-client window.
    WriteStalled,
    /// A socket write failed.
    WriteFailed,
    /// The app session could not accept an engine request; it was torn down
    /// so the app reconnects and re-registers.
    AppSessionWedged,
    /// The writer task stopped without recording a more specific reason.
    WriterStopped,
}

impl SessionEndReason {
    /// Stable snake_case name for log lines; forensics grep on these.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::PeerClosed => "peer_closed",
            Self::PeerReset => "peer_reset",
            Self::ReadError => "read_error",
            Self::SlowConsumer => "slow_consumer",
            Self::WriteStalled => "write_stalled",
            Self::WriteFailed => "write_failed",
            Self::AppSessionWedged => "app_session_wedged",
            Self::WriterStopped => "writer_stopped",
        }
    }

    /// Whether the engine, not the peer, chose to end the session.
    pub(super) fn engine_initiated(self) -> bool {
        !matches!(self, Self::PeerClosed | Self::PeerReset | Self::ReadError)
    }

    /// Classify a failed socket read.
    pub(super) fn from_read_error(error: &std::io::Error) -> Self {
        if super::read_error_is_peer_disconnect(error) {
            Self::PeerReset
        } else {
            Self::ReadError
        }
    }

    /// Classify a failed socket write: a write that made no progress is a
    /// stalled client, anything else is a broken socket.
    pub(super) fn from_write_error(error: &std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::TimedOut {
            Self::WriteStalled
        } else {
            Self::WriteFailed
        }
    }
}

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
