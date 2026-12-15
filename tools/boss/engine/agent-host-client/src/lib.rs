//! Shared Unix-socket client transport for `boss-agent-host` relays.
//!
//! The host's wire contract (see the `boss_agent_host` crate docs) is: connect,
//! send one `{"replay_from":N,"takeover":true}` line, then read the journal's
//! records, one JSON object per line, from record `N` on, followed by the
//! socket-only takeover boundary record once the previous client has been
//! fenced; every later line the client sends is a line for the agent. Both
//! directions come back as records, including the client's own lines, so what
//! the client reads is the journal and nothing else.
//!
//! Before sending anything, the client verifies who is listening: the socket's
//! directory must be private and owned by the engine's user, and the process at
//! the other end must have the engine's effective UID and the caller-expected
//! PID.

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

/// Default read chunk size for streaming `boss-agent-host` journal lines.
pub const DEFAULT_READ_CHUNK_BYTES: usize = 64 * 1024;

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

/// Where the agent host listens and which process must be listening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEndpoint {
    /// The host's Unix socket.
    pub socket_path: PathBuf,
    /// The process that must be at the other end (the `boss-agent-host`
    /// process). Connections to any other peer are refused.
    pub peer_pid: libc::pid_t,
}

impl HostEndpoint {
    pub fn new(socket_path: impl Into<PathBuf>, peer_pid: libc::pid_t) -> Self {
        Self {
            socket_path: socket_path.into(),
            peer_pid,
        }
    }
}

/// Why the client could not attach to the host.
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostFrame {
    /// A journal record from either direction.
    Record(WireRecord),
    /// The socket-only takeover boundary emitted after the host has fenced the
    /// previous client and replayed everything up to that fence.
    TakeoverBoundary,
}

/// What may stop or bound a line written to the host.
struct WriteControls {
    hook: Option<WriteHook>,
    timeout: Option<Duration>,
}

/// Reading half of a verified [`HostConnection`].
pub struct HostReader {
    reader: OwnedReadHalf,
    framer: LineFramer,
    chunk: Vec<u8>,
}

impl HostReader {
    /// The next host frames, at least one. Cancel-safe: bytes read are kept in
    /// the reader, so a read that loses a `select!` loses nothing.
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
}

/// Writing half of a verified [`HostConnection`].
pub struct HostWriter {
    writer: OwnedWriteHalf,
    writes: WriteControls,
}

impl HostWriter {
    /// Bounds each socket write. A host that stops reading (its socket buffer
    /// full) would otherwise block the writer forever; on expiry the write
    /// fails like a broken pipe so the caller can drop the link and reconnect.
    pub fn set_write_timeout(&mut self, timeout: Duration) {
        self.writes.timeout = Some(timeout);
    }

    /// Writes one line for the agent. The host journals it and echoes it back
    /// as a record.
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
        write_bytes_bounded(&mut self.writer, &framed, self.writes.timeout)
            .await
            .map_err(LinkError::Write)
    }

    /// Shuts down the write half of the underlying Unix socket.
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.writer.shutdown().await
    }
}

/// One verified connection, past its handshake.
pub struct HostConnection {
    reader: HostReader,
    writer: HostWriter,
}

impl HostConnection {
    /// Bounds each socket write. A host that stops reading (its socket buffer
    /// full) would otherwise block the writer forever; on expiry the write
    /// fails like a broken pipe so the service drops the link and reconnects.
    pub fn with_write_timeout(mut self, timeout: Duration) -> Self {
        self.writer.set_write_timeout(timeout);
        self
    }

    /// Connects, verifies the socket directory and peer process, and sends
    /// `Handshake::takeover(replay_from)`.
    pub async fn connect(
        endpoint: &HostEndpoint,
        replay_from: u64,
        write_hook: Option<WriteHook>,
    ) -> Result<Self, ConnectError> {
        Self::connect_with_write_timeout(endpoint, replay_from, write_hook, None).await
    }

    /// Connects, verifies the socket directory and peer process, and sends
    /// `Handshake::takeover(replay_from)` while bounding both the handshake
    /// write and subsequent [`Self::write_line`] calls by `write_timeout`.
    pub async fn connect_with_write_timeout(
        endpoint: &HostEndpoint,
        replay_from: u64,
        write_hook: Option<WriteHook>,
        write_timeout: Option<Duration>,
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
        let handshake = format!("{}\n", Handshake::takeover(replay_from).line());
        write_bytes_bounded(&mut writer, handshake.as_bytes(), write_timeout).await?;
        Ok(Self {
            reader: HostReader {
                reader,
                framer: LineFramer::new(),
                chunk: vec![0; DEFAULT_READ_CHUNK_BYTES],
            },
            writer: HostWriter {
                writer,
                writes: WriteControls {
                    hook: write_hook,
                    timeout: write_timeout,
                },
            },
        })
    }

    /// The next host frames, at least one. Cancel-safe: bytes read are kept in
    /// the connection, so a read that loses a `select!` loses nothing.
    pub async fn read_frames(&mut self) -> Result<Vec<HostFrame>, LinkError> {
        self.reader.read_frames().await
    }

    /// Writes one line for the agent. The host journals it and echoes it back
    /// as a record.
    pub async fn write_line(&mut self, line: &str) -> Result<(), LinkError> {
        self.writer.write_line(line).await
    }

    /// Splits this connection into independent reader and writer halves for
    /// full-duplex bridge tasks.
    pub fn into_split(self) -> (HostReader, HostWriter) {
        (self.reader, self.writer)
    }
}

async fn write_bytes_bounded(writer: &mut OwnedWriteHalf, bytes: &[u8], timeout: Option<Duration>) -> io::Result<()> {
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    match timeout {
        Some(limit) => tokio::time::timeout(limit, write).await.unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the agent host did not accept the line before the write deadline",
            ))
        }),
        None => write.await,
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
            "the agent host socket is served by process {}, not the expected agent host process {expected_pid}",
            credentials
                .pid
                .map_or_else(|| "(unknown)".to_owned(), |pid| pid.to_string()),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixListener;

    use super::*;

    #[tokio::test]
    async fn an_invalid_journal_line_is_a_protocol_error() {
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
            &HostEndpoint::new(socket, i32::try_from(std::process::id()).unwrap()),
            1,
            None,
        )
        .await
        .unwrap();
        let error = connection.read_frames().await.unwrap_err();
        assert!(matches!(error, LinkError::Protocol(_)), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refuses_non_private_socket_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = dir.path().join("h.sock");
        let _listener = UnixListener::bind(&socket).unwrap();

        let err = HostConnection::connect(
            &HostEndpoint::new(socket, i32::try_from(std::process::id()).unwrap()),
            1,
            None,
        )
        .await
        .err()
        .expect("must refuse world-readable directory");
        assert!(matches!(err, ConnectError::Refused(_)), "{err}");
    }

    #[tokio::test]
    async fn refuses_wrong_peer_pid() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("h.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let wrong_pid = i32::try_from(std::process::id()).unwrap().saturating_add(1);

        let err = HostConnection::connect(&HostEndpoint::new(socket, wrong_pid), 1, None)
            .await
            .err()
            .expect("must refuse mismatched peer pid");
        assert!(
            matches!(err, ConnectError::Refused(ref msg) if msg.contains("not the expected agent host process")),
            "{err}"
        );
    }
}
