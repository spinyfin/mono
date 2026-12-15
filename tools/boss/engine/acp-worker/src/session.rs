//! ACP v1 transport over `boss-agent-host` Unix sockets, session handshake,
//! and wire-journal takeover replay.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use boss_acp_client::common_schema::ProtocolVersion;
use boss_acp_client::connection::{
    Connection, ConnectionOptions, Incoming, PendingResponse, PreparedConnection, RequestError,
};
use boss_acp_client::framing::{Frame, LineFramer};
use boss_acp_client::journal::{Direction, UnansweredRequest, WireRecord, read_records, unanswered_requests};
use boss_acp_client::schema::{
    ClientCapabilities, CloseSessionRequest, Implementation, InitializeRequest, InitializeResponse, NewSessionRequest,
    NewSessionResponse, RequestId, RequestPermissionOutcome, RequestPermissionResponse, SessionConfigId,
    SessionConfigOption, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason as SchemaStopReason,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::queue::request_ids_equal;

/// Default client implementation name sent in ACP `initialize`.
pub const DEFAULT_CLIENT_NAME: &str = "boss-acp-worker";

/// Default timeout for waiting on `boss-agent-host` to bind and accept on its
/// Unix domain socket.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default inactivity bound while draining replay records up to
/// `boss-agent-host`'s takeover boundary. Each received frame resets the bound.
pub const DEFAULT_TAKEOVER_TIMEOUT: Duration = Duration::from_secs(10);

/// Default bound for a single setup RPC (`initialize`, `session/new`,
/// `session/set_config_option`).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Default bound for writing one newline-delimited frame to `boss-agent-host`.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bound for waiting on `session/close` during orderly shutdown.
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

const READ_CHUNK_BYTES: usize = 64 * 1024;
const BRIDGE_BUFFER_BYTES: usize = 256 * 1024;
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(25);
const MODEL_CONFIG_ID: &str = "model";

/// Where the `boss-agent-host` Unix domain socket is listening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpHostEndpoint {
    pub socket_path: PathBuf,
}

impl AcpHostEndpoint {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }
}

/// Caller-supplied, runtime-agnostic configuration for initializing a new ACP
/// v1 worker session.
///
/// Embeds no runtime names, version pins, or provider prefixes: concrete
/// drivers supply whatever version and model assertions apply to their runtime.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AcpSessionConfig {
    /// Working directory passed as `cwd` to `session/new`.
    pub cwd: PathBuf,
    /// Session title attached to `session/new` (`_meta.title`).
    pub session_title: String,
    /// Optional exact `agentInfo.version` required from `initialize`.
    pub expected_agent_version: Option<String>,
    /// Optional model option value verified or set via
    /// `session/set_config_option` when `session/new` advertises a `model`
    /// selector in `configOptions`.
    pub expected_model_option: Option<String>,
    /// Client name reported in `initialize.clientInfo.name`.
    #[builder(default = DEFAULT_CLIENT_NAME.to_owned())]
    pub client_name: String,
    /// Client version reported in `initialize.clientInfo.version`.
    #[builder(default = env!("CARGO_PKG_VERSION").to_owned())]
    pub client_version: String,
}

/// Established metadata for an ACP v1 worker session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct AcpSessionInfo {
    pub session_id: String,
    #[builder(default = 1)]
    pub protocol_version: u16,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    /// True when the agent advertised `agentCapabilities.sessionCapabilities.close`.
    #[builder(default)]
    pub supports_session_close: bool,
    pub selected_model: Option<String>,
}

/// Parameters for taking over an existing `boss-agent-host` session after a
/// client disconnect or engine restart.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AcpTakeoverConfig {
    /// First host journal sequence number to request from `boss-agent-host`
    /// (`Handshake::takeover(replay_from)`). Defaults to `1` (full replay).
    #[builder(default = 1)]
    pub replay_from: u64,
    /// Optional path to `boss-agent-host`'s on-disk `acp-journal.jsonl`. When
    /// `replay_from > 1`, earlier records (`seq < replay_from`) are read from
    /// this file and merged with socket-replayed records before reconstructing
    /// session metadata and unanswered in-flight prompts.
    pub journal_path: Option<PathBuf>,
    /// Optional known session metadata used as fallback when replaying from an
    /// offset past `initialize`/`session/new` without an on-disk journal.
    pub known_session: Option<AcpSessionInfo>,
}

impl Default for AcpTakeoverConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// Timeouts governing socket connection, takeover fencing, and RPC calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct AcpControllerTuning {
    #[builder(default = DEFAULT_CONNECT_TIMEOUT)]
    pub connect_timeout: Duration,
    #[builder(default = DEFAULT_TAKEOVER_TIMEOUT)]
    pub takeover_timeout: Duration,
    #[builder(default = DEFAULT_REQUEST_TIMEOUT)]
    pub request_timeout: Duration,
    #[builder(default = DEFAULT_WRITE_TIMEOUT)]
    pub write_timeout: Duration,
    #[builder(default = DEFAULT_CLOSE_TIMEOUT)]
    pub close_timeout: Duration,
}

impl Default for AcpControllerTuning {
    fn default() -> Self {
        Self::builder().build()
    }
}

/// ACP v1 `session/prompt` stop reason with direct projection to
/// [`boss_protocol::StopReason`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpStopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Unknown(String),
}

impl AcpStopReason {
    pub fn is_max_tokens(&self) -> bool {
        matches!(self, Self::MaxTokens)
    }

    pub fn from_wire_str(value: &str) -> Self {
        match value {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Maps an ACP turn stop reason onto Boss's shared worker stop reason.
    pub fn to_boss_stop_reason(&self) -> boss_protocol::StopReason {
        match self {
            Self::EndTurn => boss_protocol::StopReason::Completed,
            Self::Cancelled => boss_protocol::StopReason::Interrupted,
            Self::MaxTokens | Self::MaxTurnRequests | Self::Refusal | Self::Unknown(_) => {
                boss_protocol::StopReason::Other
            }
        }
    }
}

impl From<SchemaStopReason> for AcpStopReason {
    fn from(reason: SchemaStopReason) -> Self {
        match reason {
            SchemaStopReason::EndTurn => Self::EndTurn,
            SchemaStopReason::MaxTokens => Self::MaxTokens,
            SchemaStopReason::MaxTurnRequests => Self::MaxTurnRequests,
            SchemaStopReason::Refusal => Self::Refusal,
            SchemaStopReason::Cancelled => Self::Cancelled,
            other => match serde_json::to_value(other)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
            {
                Some(raw) => Self::from_wire_str(&raw),
                None => Self::Unknown(format!("{other:?}")),
            },
        }
    }
}

/// Completion outcome for one `session/prompt` turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpTurnOutcome {
    pub request_id: RequestId,
    /// Local queue id when dispatched by this controller, or `None` when the
    /// turn was adopted from a prior client via takeover replay.
    pub prompt_id: Option<u64>,
    pub stop_reason: AcpStopReason,
    /// Host journal sequence number of the `from_agent` response record, or 0
    /// when unavailable.
    pub seq: u64,
}

/// Result of calling [`crate::AcpWorkerController::close`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// Sent `session/close` (advertised by `sessionCapabilities.close`) and
    /// closed the socket writer.
    SessionClosed,
    /// Agent did not advertise `sessionCapabilities.close`; closed the socket
    /// writer directly without sending `session/close`.
    ClosedWithoutRpc,
}

/// Failure modes surfaced by the ACP worker controller.
#[derive(Debug, thiserror::Error)]
pub enum AcpWorkerError {
    #[error("connecting to boss-agent-host socket {}: {source}", path.display())]
    Connect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("timed out after {timeout:?} waiting for boss-agent-host socket {}", path.display())]
    ConnectTimeout { path: PathBuf, timeout: Duration },
    #[error("timed out after {timeout:?} waiting for boss-agent-host takeover boundary")]
    TakeoverTimeout { timeout: Duration },
    #[error("boss-agent-host closed the socket")]
    HostClosed,
    #[error("boss-agent-host socket I/O error: {0}")]
    HostIo(#[from] io::Error),
    #[error("invalid boss-agent-host wire frame: {0}")]
    HostProtocol(String),
    #[error("reading ACP wire journal {}: {source}", path.display())]
    JournalRead {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("ACP initialize returned unsupported protocolVersion {actual} (expected {expected})")]
    UnsupportedProtocolVersion { expected: u16, actual: u16 },
    #[error("ACP agent version mismatch: expected `{expected}`, got {}", actual.as_deref().unwrap_or("<missing>"))]
    AgentVersionMismatch { expected: String, actual: Option<String> },
    #[error("ACP session/new returned an empty sessionId")]
    MissingSessionId,
    #[error("ACP session/new or replay did not establish a sessionId")]
    SessionNotEstablished,
    #[error("ACP model config option mismatch: expected `{expected}`, got {}", actual.as_deref().unwrap_or("<missing>"))]
    ModelOptionMismatch { expected: String, actual: Option<String> },
    #[error("ACP `{method}` failed with JSON-RPC error {code}: {message}")]
    Rpc { method: String, code: i32, message: String },
    #[error("ACP `{method}` timed out after {timeout:?}")]
    RequestTimeout { method: String, timeout: Duration },
    #[error("ACP connection error: {0}")]
    Connection(String),
    #[error("ACP worker controller is closed")]
    Closed,
    #[error("queued prompt was withdrawn before dispatch")]
    PromptWithdrawn,
}

impl From<RequestError> for AcpWorkerError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Rpc { method, error, .. } => Self::Rpc {
                method,
                code: i32::from(error.code),
                message: error.message,
            },
            RequestError::ClosedBeforeResponse { .. } => Self::HostClosed,
            other => Self::Connection(other.to_string()),
        }
    }
}

/// One framed line received from `boss-agent-host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostFrame {
    Record(WireRecord),
    TakeoverBoundary,
}

/// Low-level `boss-agent-host` Unix socket past its `Handshake::takeover`.
#[derive(bon::Builder)]
pub(crate) struct HostSocket {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    #[builder(default)]
    framer: LineFramer,
    #[builder(default = vec![0; READ_CHUNK_BYTES])]
    chunk: Vec<u8>,
    write_timeout: Duration,
    /// Records that arrived in the same socket read immediately after
    /// `TAKEOVER_BOUNDARY_LINE`, preserved for the live bridge so nothing is lost.
    #[builder(default)]
    buffered_post_boundary: Vec<WireRecord>,
}

impl HostSocket {
    /// Connects to `socket_path` (retrying transient connect errors until
    /// `connect_timeout`) and sends `Handshake::takeover(replay_from)`.
    pub(crate) async fn connect(
        socket_path: &Path,
        replay_from: u64,
        connect_timeout: Duration,
        write_timeout: Duration,
    ) -> Result<Self, AcpWorkerError> {
        let deadline = Instant::now() + connect_timeout;
        let stream = loop {
            match UnixStream::connect(socket_path).await {
                Ok(stream) => break stream,
                Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(AcpWorkerError::ConnectTimeout {
                            path: socket_path.to_path_buf(),
                            timeout: connect_timeout,
                        });
                    }
                    let sleep_for = CONNECT_RETRY_DELAY.min(deadline.saturating_duration_since(now));
                    tokio::time::sleep(sleep_for).await;
                }
                Err(source) => {
                    return Err(AcpWorkerError::Connect {
                        path: socket_path.to_path_buf(),
                        source,
                    });
                }
            }
        };

        let (reader, mut writer) = stream.into_split();
        let handshake = format!("{}\n", boss_agent_host::Handshake::takeover(replay_from).line());
        write_with_timeout(&mut writer, handshake.as_bytes(), write_timeout).await?;

        Ok(Self {
            reader,
            writer,
            framer: LineFramer::new(),
            chunk: vec![0; READ_CHUNK_BYTES],
            write_timeout,
            buffered_post_boundary: Vec::new(),
        })
    }

    /// Reads framed records until `TAKEOVER_BOUNDARY_LINE` arrives, extending
    /// `inactivity_timeout` on every chunk that makes progress.
    pub(crate) async fn drain_until_takeover(
        &mut self,
        inactivity_timeout: Duration,
    ) -> Result<Vec<WireRecord>, AcpWorkerError> {
        let mut replayed = Vec::new();
        loop {
            let frames = tokio::time::timeout(inactivity_timeout, self.read_frames())
                .await
                .map_err(|_| AcpWorkerError::TakeoverTimeout {
                    timeout: inactivity_timeout,
                })??;
            let mut saw_boundary = false;
            for frame in frames {
                match frame {
                    HostFrame::Record(record) if !saw_boundary => replayed.push(record),
                    HostFrame::Record(record) => self.buffered_post_boundary.push(record),
                    HostFrame::TakeoverBoundary => saw_boundary = true,
                }
            }
            if saw_boundary {
                return Ok(replayed);
            }
        }
    }

    async fn read_frames(&mut self) -> Result<Vec<HostFrame>, AcpWorkerError> {
        read_host_frames(&mut self.reader, &mut self.framer, &mut self.chunk).await
    }

    /// Splits this post-takeover socket into a `PreparedConnection` bridge and
    /// background reader/writer tasks.
    ///
    /// Callers must register any pre-restart unanswered request ids on the
    /// returned [`PreparedConnection`] before calling `start()` and
    /// [`BridgeStarter::spawn`].
    pub(crate) fn into_bridge(
        self,
        first_request_id: i64,
        last_seq_tx: watch::Sender<u64>,
    ) -> (PreparedConnection<DuplexStream>, BridgeStarter) {
        let (from_agent_tx, from_agent_rx) = tokio::io::duplex(BRIDGE_BUFFER_BYTES);
        let (to_agent_tx, to_agent_rx) = tokio::io::duplex(BRIDGE_BUFFER_BYTES);
        let (from_agent_seq_tx, from_agent_seq_rx) = mpsc::unbounded_channel();
        let (to_agent_echo_tx, to_agent_echo_rx) = mpsc::unbounded_channel();

        let prepared = Connection::prepare(from_agent_rx, to_agent_tx, None, ConnectionOptions { first_request_id });

        let starter = BridgeStarter {
            reader: self.reader,
            writer: self.writer,
            framer: self.framer,
            chunk: self.chunk,
            write_timeout: self.write_timeout,
            buffered_post_boundary: self.buffered_post_boundary,
            from_agent_tx,
            to_agent_rx,
            last_seq_tx,
            from_agent_seq_tx,
            from_agent_seq_rx,
            to_agent_echo_tx,
            to_agent_echo_rx,
        };
        (prepared, starter)
    }
}

/// Echo of a `ToAgent` wire record observed from `boss-agent-host`.
#[derive(Debug, Clone)]
pub(crate) struct WireEcho {
    pub(crate) seq: u64,
    pub(crate) line: String,
}

/// Holds the unspawned halves of the `boss-agent-host` ↔ `Connection` bridge
/// until `PreparedConnection::expect_response` registrations finish.
#[derive(bon::Builder)]
pub(crate) struct BridgeStarter {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    framer: LineFramer,
    chunk: Vec<u8>,
    write_timeout: Duration,
    buffered_post_boundary: Vec<WireRecord>,
    from_agent_tx: DuplexStream,
    to_agent_rx: DuplexStream,
    last_seq_tx: watch::Sender<u64>,
    from_agent_seq_tx: mpsc::UnboundedSender<u64>,
    from_agent_seq_rx: mpsc::UnboundedReceiver<u64>,
    to_agent_echo_tx: mpsc::UnboundedSender<WireEcho>,
    to_agent_echo_rx: mpsc::UnboundedReceiver<WireEcho>,
}

/// Running bridge tasks and sideband channels for host sequence numbers.
pub(crate) struct LiveBridge {
    pub(crate) from_agent_seq_rx: mpsc::UnboundedReceiver<u64>,
    pub(crate) to_agent_echo_rx: mpsc::UnboundedReceiver<WireEcho>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl LiveBridge {
    /// Immediately aborts both bridge tasks, dropping the underlying Unix
    /// socket without sending `session/close`.
    pub(crate) fn abort(self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl BridgeStarter {
    pub(crate) fn spawn(self) -> LiveBridge {
        let Self {
            mut reader,
            mut writer,
            mut framer,
            mut chunk,
            write_timeout,
            buffered_post_boundary,
            mut from_agent_tx,
            to_agent_rx,
            last_seq_tx,
            from_agent_seq_tx,
            from_agent_seq_rx,
            to_agent_echo_tx,
            to_agent_echo_rx,
        } = self;

        let reader_task = tokio::spawn(async move {
            for record in buffered_post_boundary {
                if !forward_host_record(
                    record,
                    &last_seq_tx,
                    &from_agent_seq_tx,
                    &to_agent_echo_tx,
                    &mut from_agent_tx,
                )
                .await
                {
                    return;
                }
            }
            loop {
                let frames = match read_host_frames(&mut reader, &mut framer, &mut chunk).await {
                    Ok(frames) => frames,
                    Err(_) => break,
                };
                for frame in frames {
                    let HostFrame::Record(record) = frame else {
                        continue;
                    };
                    if !forward_host_record(
                        record,
                        &last_seq_tx,
                        &from_agent_seq_tx,
                        &to_agent_echo_tx,
                        &mut from_agent_tx,
                    )
                    .await
                    {
                        return;
                    }
                }
            }
        });

        let writer_task = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(to_agent_rx).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut framed = Vec::with_capacity(line.len() + 1);
                framed.extend_from_slice(line.as_bytes());
                framed.push(b'\n');
                if write_with_timeout(&mut writer, &framed, write_timeout).await.is_err() {
                    return;
                }
            }
            let _ = writer.shutdown().await;
        });

        LiveBridge {
            from_agent_seq_rx,
            to_agent_echo_rx,
            reader_task,
            writer_task,
        }
    }
}

async fn forward_host_record(
    record: WireRecord,
    last_seq_tx: &watch::Sender<u64>,
    from_agent_seq_tx: &mpsc::UnboundedSender<u64>,
    to_agent_echo_tx: &mpsc::UnboundedSender<WireEcho>,
    from_agent_tx: &mut DuplexStream,
) -> bool {
    last_seq_tx.send_if_modified(|current| {
        if record.seq > *current {
            *current = record.seq;
            true
        } else {
            false
        }
    });
    match record.dir {
        Direction::ToAgent => {
            let _ = to_agent_echo_tx.send(WireEcho {
                seq: record.seq,
                line: record.line,
            });
            true
        }
        Direction::FromAgent => {
            if record.invalid.is_some() || record.line.trim().is_empty() {
                return true;
            }
            let _ = from_agent_seq_tx.send(record.seq);
            let mut framed = Vec::with_capacity(record.line.len() + 1);
            framed.extend_from_slice(record.line.as_bytes());
            framed.push(b'\n');
            from_agent_tx.write_all(&framed).await.is_ok()
        }
    }
}

async fn read_host_frames(
    reader: &mut OwnedReadHalf,
    framer: &mut LineFramer,
    chunk: &mut [u8],
) -> Result<Vec<HostFrame>, AcpWorkerError> {
    loop {
        let read = reader.read(chunk).await?;
        if read == 0 {
            return Err(AcpWorkerError::HostClosed);
        }
        let mut frames = Vec::new();
        for frame in framer.push(&chunk[..read]) {
            match frame {
                Frame::Line(line) => match serde_json::from_str::<WireRecord>(&line) {
                    Ok(record) => frames.push(HostFrame::Record(record)),
                    Err(err) => {
                        if boss_agent_host::is_takeover_boundary_line(&line) {
                            frames.push(HostFrame::TakeoverBoundary);
                        } else {
                            return Err(AcpWorkerError::HostProtocol(err.to_string()));
                        }
                    }
                },
                Frame::Invalid { error, .. } => return Err(AcpWorkerError::HostProtocol(error.to_string())),
            }
        }
        if !frames.is_empty() {
            return Ok(frames);
        }
    }
}

async fn write_with_timeout(
    writer: &mut OwnedWriteHalf,
    bytes: &[u8],
    timeout: Duration,
) -> Result<(), AcpWorkerError> {
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    tokio::time::timeout(timeout, write)
        .await
        .map_err(|_| {
            AcpWorkerError::HostIo(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out writing frame to boss-agent-host",
            ))
        })?
        .map_err(AcpWorkerError::HostIo)
}

/// Runs the ACP v1 worker startup handshake (`initialize`, `session/new`, and
/// optional `session/set_config_option` for `model`) over an established
/// `Connection`.
pub(crate) async fn initialize_session(
    connection: &Connection,
    incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    from_agent_seq_rx: &mut mpsc::UnboundedReceiver<u64>,
    config: &AcpSessionConfig,
    request_timeout: Duration,
) -> Result<AcpSessionInfo, AcpWorkerError> {
    let init_request = build_initialize_request(config);
    let initialized: InitializeResponse =
        call_while_draining(connection, incoming, from_agent_seq_rx, &init_request, request_timeout).await?;

    let negotiated_version = parse_protocol_version_u16(&initialized.protocol_version);
    if initialized.protocol_version != ProtocolVersion::V1 {
        return Err(AcpWorkerError::UnsupportedProtocolVersion {
            expected: 1,
            actual: negotiated_version,
        });
    }

    let agent_name = initialized.agent_info.as_ref().map(|info| info.name.clone());
    let agent_version = initialized.agent_info.as_ref().map(|info| info.version.clone());
    if let Some(expected_version) = &config.expected_agent_version
        && agent_version.as_deref() != Some(expected_version.as_str())
    {
        return Err(AcpWorkerError::AgentVersionMismatch {
            expected: expected_version.clone(),
            actual: agent_version,
        });
    }
    let supports_session_close = initialized.agent_capabilities.session_capabilities.close.is_some();

    let new_session_request = build_new_session_request(config);
    let session: NewSessionResponse = call_while_draining(
        connection,
        incoming,
        from_agent_seq_rx,
        &new_session_request,
        request_timeout,
    )
    .await?;

    let session_id = session.session_id.to_string();
    if session_id.trim().is_empty() {
        return Err(AcpWorkerError::MissingSessionId);
    }

    let selected_model = verify_or_set_model_option(
        connection,
        incoming,
        from_agent_seq_rx,
        &session_id,
        session.config_options.as_deref(),
        config.expected_model_option.as_deref(),
        request_timeout,
    )
    .await?;

    Ok(AcpSessionInfo::builder()
        .session_id(session_id)
        .protocol_version(negotiated_version)
        .maybe_agent_name(agent_name)
        .maybe_agent_version(agent_version)
        .supports_session_close(supports_session_close)
        .maybe_selected_model(selected_model)
        .build())
}

/// Builds the ACP v1 `initialize` request advertising no client filesystem or
/// terminal capabilities (the agent owns its own tool execution).
pub fn build_initialize_request(config: &AcpSessionConfig) -> InitializeRequest {
    InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(ClientCapabilities::new())
        .client_info(Implementation::new(&config.client_name, &config.client_version))
}

/// Builds the ACP v1 `session/new` request carrying `cwd`, `mcpServers: []`,
/// and caller-supplied `session_title` in `_meta.title`.
pub fn build_new_session_request(config: &AcpSessionConfig) -> NewSessionRequest {
    let mut request = NewSessionRequest::new(&config.cwd);
    if !config.session_title.is_empty() {
        let mut meta = Map::new();
        meta.insert("title".to_owned(), json!(config.session_title));
        request = request.meta(meta);
    }
    request
}

/// Sends `session/close` when advertised by the agent, then shuts down the
/// connection's writer half.
pub(crate) async fn close_session(
    connection: &Connection,
    session: &AcpSessionInfo,
    close_timeout: Duration,
) -> Result<CloseOutcome, AcpWorkerError> {
    let outcome = if session.supports_session_close {
        let request = CloseSessionRequest::new(session.session_id.clone());
        let pending = connection
            .send_request(&request)
            .await
            .map_err(|err| AcpWorkerError::Connection(err.to_string()))?;
        tokio::time::timeout(close_timeout, pending.response())
            .await
            .map_err(|_| AcpWorkerError::RequestTimeout {
                method: "session/close".to_owned(),
                timeout: close_timeout,
            })??;
        CloseOutcome::SessionClosed
    } else {
        CloseOutcome::ClosedWithoutRpc
    };
    let _ = connection.shutdown_writer().await;
    Ok(outcome)
}

async fn verify_or_set_model_option(
    connection: &Connection,
    incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    from_agent_seq_rx: &mut mpsc::UnboundedReceiver<u64>,
    session_id: &str,
    config_options: Option<&[SessionConfigOption]>,
    expected_model_option: Option<&str>,
    request_timeout: Duration,
) -> Result<Option<String>, AcpWorkerError> {
    let advertised = config_options.and_then(find_model_option_current_value);
    match (advertised, expected_model_option) {
        (None, _) => Ok(None),
        (Some(current), None) => Ok(current),
        (Some(Some(current)), Some(expected)) if current == expected => Ok(Some(current)),
        (Some(_), Some(expected)) => {
            let request = SetSessionConfigOptionRequest::new(
                session_id.to_owned(),
                SessionConfigId::new(MODEL_CONFIG_ID),
                expected,
            );
            let response: SetSessionConfigOptionResponse =
                call_while_draining(connection, incoming, from_agent_seq_rx, &request, request_timeout).await?;
            match find_model_option_current_value(&response.config_options) {
                Some(Some(actual)) if actual == expected => Ok(Some(actual)),
                Some(actual) => Err(AcpWorkerError::ModelOptionMismatch {
                    expected: expected.to_owned(),
                    actual,
                }),
                None if !response.config_options.is_empty() => Err(AcpWorkerError::ModelOptionMismatch {
                    expected: expected.to_owned(),
                    actual: None,
                }),
                // Some minimal agents reply with `{ "configOptions": [] }` on acceptance.
                None => Ok(Some(expected.to_owned())),
            }
        }
    }
}

/// Finds a `"model"` entry in `config_options`. Returns `None` if no `"model"`
/// selector is advertised, or `Some(current_value)` if one is present.
fn find_model_option_current_value(options: &[SessionConfigOption]) -> Option<Option<String>> {
    for option in options {
        let Ok(Value::Object(obj)) = serde_json::to_value(option) else {
            continue;
        };
        if obj.get("id").and_then(Value::as_str) == Some(MODEL_CONFIG_ID) {
            let current = obj.get("currentValue").and_then(Value::as_str).map(str::to_owned);
            return Some(current);
        }
    }
    None
}

async fn call_while_draining<Req>(
    connection: &Connection,
    incoming: &mut mpsc::UnboundedReceiver<Incoming>,
    from_agent_seq_rx: &mut mpsc::UnboundedReceiver<u64>,
    request: &Req,
    timeout: Duration,
) -> Result<Req::Response, AcpWorkerError>
where
    Req: boss_acp_client::JsonRpcRequest,
{
    let method = request.method().to_owned();
    let pending: PendingResponse<Req::Response> = connection
        .send_request(request)
        .await
        .map_err(|err| AcpWorkerError::Connection(err.to_string()))?;
    let expected_id = pending.id().clone();
    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => {
                return Err(AcpWorkerError::RequestTimeout { method, timeout });
            }
            event = incoming.recv() => {
                match event {
                    Some(Incoming::ResponseArrived { id, .. }) if request_ids_equal(&id, &expected_id) => {
                        let _ = from_agent_seq_rx.try_recv();
                        return pending.response().await.map_err(AcpWorkerError::from);
                    }
                    Some(Incoming::Request { id, method: req_method, .. }) => {
                        let _ = from_agent_seq_rx.try_recv();
                        answer_unattended_agent_request(connection, id, &req_method).await;
                    }
                    Some(Incoming::Closed(_)) | None => {
                        return Err(AcpWorkerError::HostClosed);
                    }
                    Some(_) => {
                        let _ = from_agent_seq_rx.try_recv();
                    }
                }
            }
        }
    }
}

/// Automatically resolves agent-to-client requests so unattended worker
/// sessions never hang waiting for interactive UI callbacks.
pub(crate) async fn answer_unattended_agent_request(connection: &Connection, id: RequestId, method: &str) {
    if method == "session/request_permission" {
        let response = RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled);
        let _ = connection.respond(id, Ok(response)).await;
    } else {
        let _ = connection
            .respond::<Value>(id, Err(boss_acp_client::schema::Error::method_not_found()))
            .await;
    }
}

fn parse_protocol_version_u16(version: &ProtocolVersion) -> u16 {
    serde_json::to_value(version)
        .ok()
        .and_then(|value| value.as_u64())
        .and_then(|raw| u16::try_from(raw).ok())
        .unwrap_or(0)
}

/// Reconstructed session and in-flight turn state derived by replaying
/// `boss-agent-host` wire journal records.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct JournalReplayState {
    #[builder(default)]
    pub last_seq: u64,
    #[builder(default)]
    pub max_client_numeric_id: i64,
    pub protocol_version: Option<u16>,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    #[builder(default)]
    pub supports_session_close: bool,
    pub session_id: Option<String>,
    pub selected_model: Option<String>,
    /// Unanswered `ToAgent` `session/prompt` requests still awaiting their
    /// JSON-RPC response at the end of the replayed journal.
    #[builder(default)]
    pub in_flight_prompts: Vec<UnansweredRequest>,
    /// Unanswered `FromAgent` requests (e.g. pending permission requests).
    #[builder(default)]
    pub unanswered_agent_requests: Vec<UnansweredRequest>,
    /// Turns whose `session/prompt` response already arrived in the replayed
    /// records.
    #[builder(default)]
    pub completed_turns: Vec<AcpTurnOutcome>,
    /// True if a `ToAgent` `session/cancel` followed the currently active
    /// unanswered `session/prompt`.
    #[builder(default)]
    pub cancel_sent_for_active_turn: bool,
}

impl JournalReplayState {
    /// First safe numeric JSON-RPC request id strictly above every numeric
    /// client request id seen in the journal (minimum `1`).
    pub fn next_request_id(&self) -> i64 {
        self.max_client_numeric_id.saturating_add(1).max(1)
    }

    /// Converts recovered session metadata into [`AcpSessionInfo`], falling
    /// back to `fallback` for fields established prior to an incremental replay
    /// window.
    pub fn into_session_info(&self, fallback: Option<&AcpSessionInfo>) -> Result<AcpSessionInfo, AcpWorkerError> {
        let session_id = self
            .session_id
            .clone()
            .or_else(|| fallback.map(|info| info.session_id.clone()))
            .filter(|id| !id.trim().is_empty())
            .ok_or(AcpWorkerError::SessionNotEstablished)?;
        let protocol_version = self
            .protocol_version
            .or_else(|| fallback.map(|info| info.protocol_version))
            .unwrap_or(1);
        let agent_name = self
            .agent_name
            .clone()
            .or_else(|| fallback.and_then(|info| info.agent_name.clone()));
        let agent_version = self
            .agent_version
            .clone()
            .or_else(|| fallback.and_then(|info| info.agent_version.clone()));
        let supports_session_close =
            self.supports_session_close || fallback.is_some_and(|info| info.supports_session_close);
        let selected_model = self
            .selected_model
            .clone()
            .or_else(|| fallback.and_then(|info| info.selected_model.clone()));

        Ok(AcpSessionInfo::builder()
            .session_id(session_id)
            .protocol_version(protocol_version)
            .maybe_agent_name(agent_name)
            .maybe_agent_version(agent_version)
            .supports_session_close(supports_session_close)
            .maybe_selected_model(selected_model)
            .build())
    }
}

/// Reads an on-disk `boss-agent-host` journal file, tolerating a torn final
/// line, and optionally filtering to records strictly before `before_seq`.
pub fn read_journal_prefix(path: &Path, before_seq: Option<u64>) -> Result<Vec<WireRecord>, AcpWorkerError> {
    let file = File::open(path).map_err(|source| AcpWorkerError::JournalRead {
        path: path.to_path_buf(),
        source,
    })?;
    let records = read_records(BufReader::new(file)).map_err(|source| AcpWorkerError::JournalRead {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(match before_seq {
        Some(limit) => records.into_iter().filter(|rec| rec.seq < limit).collect(),
        None => records,
    })
}

/// Merges two slices of `WireRecord` (for example an on-disk journal prefix and
/// socket-replayed tail) ordered and deduplicated by `seq`.
pub fn merge_records_by_seq(prefix: Vec<WireRecord>, tail: Vec<WireRecord>) -> Vec<WireRecord> {
    let mut by_seq = BTreeMap::new();
    for record in prefix.into_iter().chain(tail) {
        by_seq.insert(record.seq, record);
    }
    by_seq.into_values().collect()
}

/// Replays a sequence of `boss-agent-host` wire records to reconstruct session
/// metadata, the next safe request id, completed turns, and any unanswered
/// in-flight `session/prompt` requests.
pub fn replay_journal_records(records: &[WireRecord]) -> JournalReplayState {
    let mut state = JournalReplayState::default();
    let mut client_methods: HashMap<String, String> = HashMap::new();
    let mut prompt_request_keys: HashSet<String> = HashSet::new();
    let mut last_cancel_seq: Option<u64> = None;

    for record in records {
        if record.seq > state.last_seq {
            state.last_seq = record.seq;
        }
        if record.invalid.is_some() {
            continue;
        }
        let Ok(Value::Object(message)) = serde_json::from_str::<Value>(&record.line) else {
            continue;
        };

        let id = message
            .get("id")
            .and_then(|value| serde_json::from_value::<RequestId>(value.clone()).ok());
        let method = message.get("method").and_then(Value::as_str);

        match record.dir {
            Direction::ToAgent => {
                if let Some(RequestId::Number(num)) = &id
                    && *num > state.max_client_numeric_id
                {
                    state.max_client_numeric_id = *num;
                }
                if let Some(method_name) = method {
                    if let Some(req_id) = &id {
                        let key = canonical_request_id(req_id);
                        client_methods.insert(key.clone(), method_name.to_owned());
                        if method_name == "session/prompt" {
                            prompt_request_keys.insert(key);
                        }
                    }
                    if method_name == "session/cancel" {
                        last_cancel_seq = Some(record.seq);
                    }
                    if state.session_id.is_none()
                        && let Some(sid) = message
                            .get("params")
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str)
                        && !sid.trim().is_empty()
                    {
                        state.session_id = Some(sid.to_owned());
                    }
                }
            }
            Direction::FromAgent => {
                if let Some(method_name) = method {
                    if method_name == "session/update"
                        && state.session_id.is_none()
                        && let Some(sid) = message
                            .get("params")
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str)
                        && !sid.trim().is_empty()
                    {
                        state.session_id = Some(sid.to_owned());
                    }
                    continue;
                }
                let Some(req_id) = id else {
                    continue;
                };
                let key = canonical_request_id(&req_id);
                let Some(result) = message.get("result") else {
                    continue;
                };
                match client_methods.get(&key).map(String::as_str) {
                    Some("initialize") => {
                        if let Some(version) = result
                            .get("protocolVersion")
                            .and_then(Value::as_u64)
                            .and_then(|v| u16::try_from(v).ok())
                        {
                            state.protocol_version = Some(version);
                        }
                        if let Some(info) = result.get("agentInfo") {
                            if let Some(name) = info.get("name").and_then(Value::as_str) {
                                state.agent_name = Some(name.to_owned());
                            }
                            if let Some(version) = info.get("version").and_then(Value::as_str) {
                                state.agent_version = Some(version.to_owned());
                            }
                        }
                        if result
                            .pointer("/agentCapabilities/sessionCapabilities/close")
                            .is_some_and(|value| !value.is_null())
                        {
                            state.supports_session_close = true;
                        }
                    }
                    Some("session/new") => {
                        if let Some(sid) = result.get("sessionId").and_then(Value::as_str)
                            && !sid.trim().is_empty()
                        {
                            state.session_id = Some(sid.to_owned());
                        }
                        if let Some(model) = extract_model_from_json_config_options(result.get("configOptions")) {
                            state.selected_model = Some(model);
                        }
                    }
                    Some("session/set_config_option") => {
                        if let Some(model) = extract_model_from_json_config_options(result.get("configOptions")) {
                            state.selected_model = Some(model);
                        }
                    }
                    Some("session/prompt") => {
                        if let Some(raw_stop) = result.get("stopReason").and_then(Value::as_str) {
                            state.completed_turns.push(AcpTurnOutcome {
                                request_id: req_id,
                                prompt_id: None,
                                stop_reason: AcpStopReason::from_wire_str(raw_stop),
                                seq: record.seq,
                            });
                        }
                    }
                    None if !prompt_request_keys.contains(&key) => {
                        // Fallback when replaying a tail after a prompt was sent
                        // before the replay window: a result with `stopReason`
                        // is unambiguously a `session/prompt` response.
                        if let Some(raw_stop) = result.get("stopReason").and_then(Value::as_str) {
                            state.completed_turns.push(AcpTurnOutcome {
                                request_id: req_id,
                                prompt_id: None,
                                stop_reason: AcpStopReason::from_wire_str(raw_stop),
                                seq: record.seq,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    for open in unanswered_requests(records) {
        match open.dir {
            Direction::ToAgent if open.method == "session/prompt" => {
                state.in_flight_prompts.push(open);
            }
            Direction::FromAgent => {
                state.unanswered_agent_requests.push(open);
            }
            Direction::ToAgent => {}
        }
    }

    if let Some(active) = state.in_flight_prompts.last()
        && let Some(cancel_seq) = last_cancel_seq
        && cancel_seq > active.seq
    {
        state.cancel_sent_for_active_turn = true;
    }

    state
}

fn canonical_request_id(id: &RequestId) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| id.to_string())
}

fn extract_model_from_json_config_options(options: Option<&Value>) -> Option<String> {
    let options = options?.as_array()?;
    for option in options {
        if option.get("id").and_then(Value::as_str) == Some(MODEL_CONFIG_ID)
            && let Some(value) = option.get("currentValue").and_then(Value::as_str)
        {
            return Some(value.to_owned());
        }
    }
    None
}
