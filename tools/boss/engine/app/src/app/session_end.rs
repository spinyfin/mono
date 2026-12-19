//! Why a frontend socket session ended, and who was on the other end.
//!
//! Every frontend client — the macOS app, each `boss` CLI invocation, probes —
//! logs one `frontend connected` line and one `frontend disconnected` line.
//! Both carry the peer's pid, process name and trust tier so a burst of
//! connections can be attributed to the client that caused it, and the
//! disconnect line names the reason so a reconnect storm can be told apart
//! from a slow consumer the engine evicted.

/// The single reason a frontend session ended. The first reason recorded wins:
/// a write failure triggers the shutdown and the writer task's exit path then
/// triggers it again, and the log must name the cause rather than the echo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEndReason {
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
    pub fn as_str(self) -> &'static str {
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
    pub fn engine_initiated(self) -> bool {
        !matches!(self, Self::PeerClosed | Self::PeerReset | Self::ReadError)
    }

    /// Classify a failed socket read.
    pub fn from_read_error(error: &std::io::Error) -> Self {
        if read_error_is_peer_disconnect(error) {
            Self::PeerReset
        } else {
            Self::ReadError
        }
    }

    /// Classify a failed socket write: a write that made no progress is a
    /// stalled client, anything else is a broken socket.
    pub fn from_write_error(error: &std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::TimedOut {
            Self::WriteStalled
        } else {
            Self::WriteFailed
        }
    }
}

/// Whether a socket read error means the peer went away, as opposed to the
/// engine failing. Linux reports `ECONNRESET` on a Unix stream whose peer
/// closed while frames were still unread in its receive buffer: the normal
/// end of a `boss` CLI invocation that exits on its reply without draining
/// later pushes, or of the app quitting mid-burst. macOS reports the same
/// close as plain EOF. Either way the session simply ends.
pub fn read_error_is_peer_disconnect(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
    )
}
