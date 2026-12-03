//! The service's end of the agent host's socket.
//!
//! The host's wire contract (see the `boss_agent_host` crate docs) is: connect,
//! send one `{"replay_from":N,"takeover":true}` line, then read the journal's
//! records, one JSON object per line, from record `N` on, followed by the
//! socket-only takeover boundary record once the previous client has been
//! fenced; every later line the client sends is a line for the agent. Both
//! directions come back as records, including the client's own lines, so what
//! the service reads is the journal and nothing else.
//!
//! Before it says anything, the service checks who is listening, the way the
//! inbox client does: the socket's directory must be private and owned by the
//! engine's user, and the process at the other end must be the one the caller
//! expects.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use boss_acp_client::framing::{Frame, LineFramer};
use boss_agent_host::Handshake;
use boss_agent_host::journal::WireRecord;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::intent::REPLAY_READ_BUFFER_BYTES;

/// Optional hook invoked before each line is written to the host socket.
/// Returning `false` simulates a broken-pipe write failure before the line
/// reaches the host. Used by tests; `None` in production.
#[derive(Clone)]
pub struct WriteHook(Arc<dyn Fn(&str) -> bool + Send + Sync>);

impl WriteHook {
    pub fn new(hook: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(hook))
    }

    fn allow(&self, line: &str) -> bool {
        (self.0)(line)
    }
}

impl std::fmt::Debug for WriteHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriteHook(..)")
    }
}

/// Where the agent host listens and who must be listening.
#[derive(Debug, Clone)]
pub struct HostEndpoint {
    /// The host's Unix socket.
    pub socket_path: PathBuf,
    /// The process that must be at the other end: the coordinator's pane
    /// process, which is the agent host. The service refuses any other peer.
    pub peer_pid: libc::pid_t,
}

/// Why the service could not attach to the host.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The thing at the socket is not the agent host the engine launched.
    /// Retrying cannot change that.
    #[error("{0}")]
    Refused(String),
    /// The host is not reachable right now.
    #[error("connecting to the agent host: {0}")]
    Io(#[from] io::Error),
}

/// Why a connection to the host ended.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("the agent host closed the connection")]
    Closed,
    #[error("reading from the agent host failed: {0}")]
    Read(io::Error),
    #[error("writing to the agent host failed: {0}")]
    Write(io::Error),
    /// The host sent something that is not a journal record.
    #[error("the agent host sent a line that is not a journal record: {0}")]
    Protocol(String),
}

/// One framed line received from the agent host.
#[derive(Debug)]
pub enum HostFrame {
    /// A journal record from either direction.
    Record(WireRecord),
    /// The socket-only takeover boundary emitted after the host has fenced the
    /// previous client and replayed everything up to that fence.
    TakeoverBoundary,
}

/// One verified connection, past its handshake.
pub struct HostConnection {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    framer: LineFramer,
    chunk: Vec<u8>,
    writes: WriteControls,
}

/// What may stop or bound a line written to the host.
struct WriteControls {
    hook: Option<WriteHook>,
    timeout: Option<Duration>,
}

impl HostConnection {
    /// Bounds each socket write. A host that stops reading (its socket buffer
    /// full) would otherwise block the writer forever; on expiry the write
    /// fails like a broken pipe so the service drops the link and reconnects.
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.writes.timeout = Some(timeout);
        self
    }

    /// Connects, verifies the peer, and asks for the journal from `replay_from`
    /// with opt-in takeover fencing.
    pub async fn connect(
        endpoint: &HostEndpoint,
        replay_from: u64,
        write_hook: Option<WriteHook>,
    ) -> Result<Self, ConnectError> {
        if let Some(dir) = endpoint.socket_path.parent()
            && let Some(problem) = boss_engine_utils::host::private_directory_problem(dir)?
        {
            return Err(ConnectError::Refused(format!(
                "the agent host's socket directory must be private and owned by the engine user, but {problem}"
            )));
        }
        let stream = UnixStream::connect(&endpoint.socket_path).await?;
        verify_peer(&stream, endpoint.peer_pid)?;
        let (reader, mut writer) = stream.into_split();
        writer
            .write_all(format!("{}\n", Handshake::takeover(replay_from).line()).as_bytes())
            .await?;
        Ok(Self {
            reader,
            writer,
            framer: LineFramer::new(),
            chunk: vec![0; REPLAY_READ_BUFFER_BYTES],
            writes: WriteControls {
                hook: write_hook,
                timeout: None,
            },
        })
    }

    /// The next host frames, at least one. Cancel-safe: bytes read are
    /// kept in the connection, so a read that loses a `select!` loses nothing.
    pub async fn read_frames(&mut self) -> Result<Vec<HostFrame>, LinkError> {
        loop {
            let read = self.reader.read(&mut self.chunk).await.map_err(LinkError::Read)?;
            if read == 0 {
                // A final line without its terminator is the host dying
                // mid-write; the journal still has the whole record.
                return Err(LinkError::Closed);
            }
            let mut frames = Vec::new();
            for frame in self.framer.push(&self.chunk[..read]) {
                match frame {
                    Frame::Line(line) => {
                        // Parse the journal record first so screenshot-bearing
                        // replay lines are decoded once. The boundary is a
                        // different shape, so the predicate runs only when
                        // that parse fails.
                        match serde_json::from_str::<WireRecord>(&line) {
                            Ok(record) => frames.push(HostFrame::Record(record)),
                            Err(err) => {
                                if boss_agent_host::is_takeover_boundary_line(&line) {
                                    frames.push(HostFrame::TakeoverBoundary);
                                } else {
                                    return Err(LinkError::Protocol(err.to_string()));
                                }
                            }
                        }
                    }
                    Frame::Invalid { error, .. } => return Err(LinkError::Protocol(error.to_string())),
                }
            }
            if !frames.is_empty() {
                return Ok(frames);
            }
        }
    }

    /// Writes one line for the agent. The host journals it and echoes it back
    /// as a record, which is how the reducer sees what the service sent.
    pub async fn write_line(&mut self, line: &str) -> Result<(), LinkError> {
        if let Some(hook) = &self.writes.hook
            && !hook.allow(line)
        {
            return Err(LinkError::Write(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "write hook rejected the line before the host journalled it",
            )));
        }
        let mut framed = Vec::with_capacity(line.len() + 1);
        framed.extend_from_slice(line.as_bytes());
        framed.push(b'\n');
        // One write: the host drops a line cut short, never half-delivers it.
        let write = async {
            self.writer.write_all(&framed).await?;
            self.writer.flush().await
        };
        match self.writes.timeout {
            Some(limit) => tokio::time::timeout(limit, write).await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the agent host did not accept the line before the write deadline",
                ))
            }),
            None => write.await,
        }
        .map_err(LinkError::Write)
    }
}

fn verify_peer(stream: &UnixStream, expected_pid: libc::pid_t) -> Result<(), ConnectError> {
    let credentials = boss_engine_utils::host::unix_peer_cred(stream).map_err(ConnectError::Io)?;
    if credentials.uid != boss_engine_utils::host::effective_uid() {
        return Err(ConnectError::Refused(
            "the agent host socket is served by another user".to_owned(),
        ));
    }
    if credentials.pid != Some(expected_pid) {
        return Err(ConnectError::Refused(format!(
            "the agent host socket is served by process {}, not the coordinator pane process {expected_pid}",
            credentials
                .pid
                .map_or_else(|| "(unknown)".to_owned(), |pid| pid.to_string()),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_invalid_journal_line_is_a_protocol_error() {
        use std::os::unix::fs::PermissionsExt;

        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("h.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let _ = lines.next_line().await;
            write.write_all(b"this is not a journal record\n").await.unwrap();
        });
        let mut connection = HostConnection::connect(
            &HostEndpoint {
                socket_path: socket,
                peer_pid: i32::try_from(std::process::id()).unwrap(),
            },
            1,
            None,
        )
        .await
        .unwrap();
        let error = connection.read_frames().await.unwrap_err();
        assert!(matches!(error, LinkError::Protocol(_)), "{error}");
        server.await.unwrap();
    }
}
