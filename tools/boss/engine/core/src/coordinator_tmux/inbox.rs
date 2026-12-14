//! Composer-independent delivery to Claude Code's local inbox.
//!
//! A successful write is not delivery: inbound policy can hold or refuse the
//! message. A correlated transcript input or delivered receipt confirms delivery.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use super::{CoordinatorTmuxRecord, Tmux};

#[path = "inbox_turn.rs"]
mod turn;
pub use turn::TurnObserver;

#[cfg(test)]
#[path = "inbox_tests.rs"]
mod tests;

#[async_trait::async_trait]
pub trait HandoffDelivery: Send + Sync {
    async fn deliver(&self, tmux: &Tmux, record: &CoordinatorTmuxRecord, prompt: &str) -> Result<()>;

    async fn deliver_locked<'a>(
        &'a self,
        tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>> {
        self.deliver(tmux, record, prompt).await?;
        drop(guard);
        Ok(Box::pin(self.turn_ended(tmux, record)))
    }

    /// Resolves once the turn that began with the delivered request has ended.
    /// Implementations that cannot observe turn boundaries never resolve, so
    /// the grace deadline remains the only exit besides a fresh write.
    async fn turn_ended(&self, _tmux: &Tmux, _record: &CoordinatorTmuxRecord) {
        std::future::pending::<()>().await
    }

    /// Deliver a prompt whose acceptance matters now but whose confirmation
    /// may legitimately outlast [`DELIVERY_TIMEOUT`]: on the terminal backend
    /// the coordinator reads its inbox at an input boundary, and on the chat
    /// backend the turn queue waits for any active turn to finish, so a request
    /// the coordinator made itself mid-turn (`boss handoff show --redeliver`)
    /// is only confirmed when that turn ends. Resolves once the transport has
    /// accepted the prompt (inbox frame written or intent-log entry durable),
    /// releasing `guard`, and returns the confirmation for the caller to await
    /// separately. Implementations without a separate acceptance step confirm
    /// in full before returning.
    async fn deliver_accepted<'a>(
        &'a self,
        tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<PendingConfirmation> {
        self.deliver(tmux, record, prompt).await?;
        drop(guard);
        Ok(Box::pin(std::future::ready(Ok(
            Box::pin(std::future::pending()) as PendingTurnEnd
        ))))
    }
}

/// Confirmation of a delivery already accepted by the transport (inbox frame
/// written or chat intent logged); see [`HandoffDelivery::deliver_accepted`].
pub type PendingConfirmation =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<PendingTurnEnd>> + Send + 'static>>;

/// End of the turn started by a confirmed delivery (transcript `end_turn` for
/// the inbox transport, ACP `session/prompt` response for the chat transport).
pub type PendingTurnEnd = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;

/// Bound on registration lookup, connect and delivery confirmation. Delivery
/// has its own deadline and never consumes the handoff grace period. It is
/// deliberately generous: a coordinator mid-turn may hold the message until
/// the turn reaches an input boundary.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

/// Bound on confirming a credential delivery after its frame was accepted
/// (see [`HandoffDelivery::deliver_accepted`]). A coordinator that requested
/// the credential itself mid-turn reads it only when that turn ends, so this
/// is far longer than [`DELIVERY_TIMEOUT`]; expiry is audited, never retried
/// blindly.
pub const AUTHORIZATION_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// `--settings` JSON the production coordinator launches with. Claude Code's
/// inbound values are `accept`, `hold`, and `refuse`. Delivery confirms only
/// when the coordinator accepts cross-session input (`hold` needs an
/// interactive dialog; `refuse` drops the request), so this is set to
/// `accept` rather than inherited from user or default configuration.
pub const COORDINATOR_INBOUND_SETTINGS: &str = r#"{"crossSessionInbound":"accept"}"#;

/// Returns `Some(level)` when `effort` is an explicit non-default effort level.
pub fn non_default_effort(effort: Option<&str>) -> Option<&str> {
    effort
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "default")
}

/// Build inline `--settings` / ACP `options.settings` JSON for the interactive
/// coordinator, adding `effortLevel` only when `effort` is non-default.
pub fn coordinator_inline_settings_json(base_json: Option<&str>, effort: Option<&str>) -> Result<String> {
    let raw = base_json.unwrap_or(COORDINATOR_INBOUND_SETTINGS);
    let Some(level) = non_default_effort(effort) else {
        return Ok(raw.to_owned());
    };
    let mut parsed: Value =
        serde_json::from_str(raw).with_context(|| format!("invalid coordinator inline settings JSON: {raw}"))?;
    let Some(obj) = parsed.as_object_mut() else {
        bail!("coordinator inline settings must be a JSON object");
    };
    obj.insert("effortLevel".to_owned(), json!(level));
    Ok(parsed.to_string())
}

/// Auto-compact window passed to `claude --autocompact` when the
/// `coordinator_autocompact` experiment is active for a fresh session.
pub const COORDINATOR_AUTO_COMPACT_WINDOW: &str = "150k";

/// Shared production command. The brief is never part of it: the terminal
/// relay delivers it from a private file (see [`relay_launch_command`]).
fn coordinator_launch_command(
    executable: &str,
    model: &str,
    effort: Option<&str>,
    auto_compact_window: Option<&str>,
) -> String {
    let effort_arg = non_default_effort(effort)
        .map(|level| format!(" --effort {}", boss_ssh_transport::shell_quote(level)))
        .unwrap_or_default();
    let mut command = format!(
        "exec {} --model {}{} --permission-mode auto --settings {}",
        boss_ssh_transport::shell_quote(executable),
        boss_ssh_transport::shell_quote(model),
        effort_arg,
        boss_ssh_transport::shell_quote(COORDINATOR_INBOUND_SETTINGS)
    );
    if let Some(window) = auto_compact_window {
        command.push_str(&format!(" --autocompact {}", boss_ssh_transport::shell_quote(window)));
    }
    command
}

/// The exact pane command `start_new` runs when no auto-compact window override
/// is set: the coordinator behind the terminal relay that delivers the private
/// brief from `input_dir`.
pub fn relay_launch_command(input_dir: &Path, executable: &str, model: &str) -> String {
    relay_launch_command_with_effort(input_dir, executable, model, None)
}

/// Launch with an explicit effort setting.
pub fn relay_launch_command_with_effort(
    input_dir: &Path,
    executable: &str,
    model: &str,
    effort: Option<&str>,
) -> String {
    relay_launch_command_with_effort_and_autocompact(input_dir, executable, model, effort, None)
}

/// Launch with an auto-compact window override.
pub fn relay_launch_command_with_autocompact(
    input_dir: &Path,
    executable: &str,
    model: &str,
    auto_compact_window: Option<&str>,
) -> String {
    relay_launch_command_with_effort_and_autocompact(input_dir, executable, model, None, auto_compact_window)
}

/// Launch with both effort and auto-compact settings.
pub fn relay_launch_command_with_effort_and_autocompact(
    input_dir: &Path,
    executable: &str,
    model: &str,
    effort: Option<&str>,
    auto_compact_window: Option<&str>,
) -> String {
    let driver_command = coordinator_launch_command(executable, model, effort, auto_compact_window);
    format!(
        "exec {}",
        crate::driver::initial_prompt::launcher_command(
            &boss_ssh_transport::shell_quote(&input_dir.to_string_lossy()),
            driver_command
                .strip_prefix("exec ")
                .expect("coordinator command starts with exec"),
        )
    )
}

pub struct ClaudeInbox;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    pid: libc::pid_t,
    session_id: String,
    messaging_socket_path: PathBuf,
    peer_protocol: u32,
    cwd: PathBuf,
}

/// Accept only the relay's direct grandchild, or a legacy direct pane process.
fn descends_from(
    pid: libc::pid_t,
    ancestor: libc::pid_t,
    parent_of: impl Fn(libc::pid_t) -> Option<libc::pid_t>,
) -> bool {
    pid == ancestor || parent_of(pid).and_then(parent_of) == Some(ancestor)
}

/// The coordinator pane runs the terminal relay, which supervises Claude two
/// forks below it, so the pane pid is not Claude's pid. Claude registers under
/// its own pid: pick the registered session whose process runs below the pane.
pub async fn resolve_claude_pid(sessions: &Path, pane_pid: libc::pid_t) -> Result<libc::pid_t> {
    let mut entries = tokio::fs::read_dir(sessions)
        .await
        .context("reading the Claude session registrations")?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|stem| stem.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if descends_from(pid, pane_pid, |pid| {
            crate::worker_registry::parent_pid(pid).ok().flatten()
        }) {
            return Ok(pid);
        }
    }
    bail!("no Claude inbox registration under coordinator pane process {pane_pid}")
}

/// Returns the live Claude pid, its config directory, and its session registration.
async fn read_registration(
    tmux: &Tmux,
    record: &CoordinatorTmuxRecord,
) -> Result<(libc::pid_t, PathBuf, Registration)> {
    let pane_pid = super::pane_pid(tmux, record).await?;
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .context("Claude config directory is unavailable")?;
    let sessions = config.join("sessions");
    let pid = resolve_claude_pid(&sessions, pane_pid).await?;
    let bytes = tokio::fs::read(sessions.join(format!("{pid}.json")))
        .await
        .context("reading the live coordinator's Claude inbox registration")?;
    let registration: Registration =
        serde_json::from_slice(&bytes).context("coordinator does not advertise a supported local inbox")?;
    if registration.pid != pid || registration.peer_protocol != 1 || registration.session_id.is_empty() {
        bail!("coordinator inbox registration does not match the live process or supported protocol");
    }
    Ok((pid, config, registration))
}

#[async_trait::async_trait]
impl HandoffDelivery for ClaudeInbox {
    async fn deliver(&self, tmux: &Tmux, record: &CoordinatorTmuxRecord, prompt: &str) -> Result<()> {
        let stages = Arc::new(Stages::new());
        let delivery = async {
            let (pid, config, registration) = read_registration(tmux, record).await?;
            stages.reached("registration_read");
            inject(
                &registration.messaging_socket_path,
                pid,
                &registration.session_id,
                prompt,
                &crate::coordinator_handoff::transcript_projects_dir_in_config(&config, &registration.cwd)
                    .join(format!("{}.jsonl", registration.session_id)),
                stages.clone(),
                || {},
            )
            .await?
            .confirm()
            .await
            .map(|_| ())
        };
        match tokio::time::timeout(DELIVERY_TIMEOUT, delivery).await {
            Ok(result) => result,
            Err(_) => Err(stages.expiry_error()),
        }
    }

    async fn deliver_locked<'a>(
        &'a self,
        tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>> {
        let stages = Arc::new(Stages::new());
        let delivery = async {
            let (pid, config, registration) = read_registration(tmux, record).await?;
            stages.reached("registration_read");
            inject(
                &registration.messaging_socket_path,
                pid,
                &registration.session_id,
                prompt,
                &crate::coordinator_handoff::transcript_projects_dir_in_config(&config, &registration.cwd)
                    .join(format!("{}.jsonl", registration.session_id)),
                stages.clone(),
                || {
                    drop(guard);
                    stages.reached("lifecycle_lock_released");
                },
            )
            .await?
            .confirm()
            .await
        };
        let observer = match tokio::time::timeout(DELIVERY_TIMEOUT, delivery).await {
            Ok(result) => result?,
            Err(_) => return Err(stages.expiry_error()),
        };
        Ok(Box::pin(observer.wait()))
    }

    async fn deliver_accepted<'a>(
        &'a self,
        tmux: &'a Tmux,
        record: &'a CoordinatorTmuxRecord,
        prompt: &str,
        guard: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<PendingConfirmation> {
        let stages = Arc::new(Stages::new());
        let acceptance = async {
            let (pid, config, registration) = read_registration(tmux, record).await?;
            stages.reached("registration_read");
            inject(
                &registration.messaging_socket_path,
                pid,
                &registration.session_id,
                prompt,
                &crate::coordinator_handoff::transcript_projects_dir_in_config(&config, &registration.cwd)
                    .join(format!("{}.jsonl", registration.session_id)),
                stages.clone(),
                || {
                    drop(guard);
                    stages.reached("lifecycle_lock_released");
                },
            )
            .await
        };
        let injected = match tokio::time::timeout(DELIVERY_TIMEOUT, acceptance).await {
            Ok(result) => result?,
            Err(_) => return Err(stages.expiry_error()),
        };
        Ok(Box::pin(async move {
            injected
                .confirm()
                .await
                .map(|observer| Box::pin(observer.wait()) as PendingTurnEnd)
        }))
    }
}

/// Records each delivery stage for audit and remembers the last one reached,
/// so a deadline expiry can say where delivery stopped instead of only that
/// it did.
struct Stages {
    started: std::time::Instant,
    last: std::sync::Mutex<Option<&'static str>>,
}

impl Stages {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            last: std::sync::Mutex::new(None),
        }
    }

    fn reached(&self, stage: &'static str) {
        crate::audit::record_event(
            "coordinator_inbox_delivery_stage",
            &json!({"stage": stage, "elapsed_ms": self.started.elapsed().as_millis(), "ts_epoch_ms": boss_engine_utils::epoch_time::now_epoch_ms()}),
        );
        tracing::info!(
            stage,
            elapsed_ms = self.started.elapsed().as_millis(),
            "coordinator inbox delivery"
        );
        if let Ok(mut last) = self.last.lock() {
            *last = Some(stage);
        }
    }

    fn last(&self) -> Option<&'static str> {
        self.last.lock().ok().and_then(|last| *last)
    }

    /// The error for a [`DELIVERY_TIMEOUT`] expiry, naming the furthest stage
    /// reached so a stall can be located.
    fn expiry_error(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "coordinator prompt delivery deadline ({}s) expired {}",
            DELIVERY_TIMEOUT.as_secs(),
            expiry_location(self.last())
        )
    }
}

/// Where a delivery stood when its deadline expired, in human-readable terms.
fn expiry_location(last_stage: Option<&str>) -> &'static str {
    match last_stage {
        None => "before the coordinator's Claude inbox registration could be read",
        Some("registration_read") => "while connecting to the coordinator's inbox socket",
        Some("connected") => "while writing the request to the coordinator's inbox",
        Some("frame_written" | "lifecycle_lock_released") => {
            "after the request was written to the coordinator's inbox: the coordinator did not accept it as input before the deadline (it is mid-turn, or its inbound policy is holding cross-session messages)"
        }
        Some(_) => "after the request was written to the coordinator's inbox",
    }
}

struct ReceiptSocket(PathBuf);

fn receipt_address(path: &Path) -> Result<String> {
    let path = path.to_str().context("Claude inbox paths must be UTF-8")?;
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'/' | b':' => encoded.push(byte as char),
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    Ok(format!("uds:{encoded}"))
}

impl Drop for ReceiptSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Deliver to a known local Claude session and confirm its input or receipt.
/// The caller supplies a deadline. Used by the reset adapter and native compatibility test.
pub async fn deliver(path: &Path, pid: libc::pid_t, session_id: &str, prompt: &str, transcript: &Path) -> Result<()> {
    deliver_observed(path, pid, session_id, prompt, transcript, || {})
        .await
        .map(|_| ())
}

/// Deliver and retain the pre-injection transcript cursor for turn completion.
pub async fn deliver_with_turn(
    path: &Path,
    pid: libc::pid_t,
    session_id: &str,
    prompt: &str,
    transcript: &Path,
) -> Result<TurnObserver> {
    deliver_observed(path, pid, session_id, prompt, transcript, || {}).await
}

async fn deliver_observed(
    path: &Path,
    pid: libc::pid_t,
    session_id: &str,
    prompt: &str,
    transcript: &Path,
    sent: impl FnOnce() + Send,
) -> Result<TurnObserver> {
    inject(path, pid, session_id, prompt, transcript, Arc::new(Stages::new()), sent)
        .await?
        .confirm()
        .await
}

/// A frame the coordinator's inbox has accepted but not yet confirmed as
/// input. [`Self::confirm`] waits for the correlated transcript record or
/// receipt; dropping it withdraws nothing (the message stays queued).
struct Injected {
    transcript: TranscriptCursors,
    stream: UnixStream,
    receipt: ReceiptListener,
    frame: FrameIdentity,
    stages: Arc<Stages>,
}

/// Two reads of the transcript positioned at the pre-injection cursor: one
/// consumed by delivery confirmation, one kept for turn completion.
struct TranscriptCursors {
    confirmation: tokio::fs::File,
    turn: tokio::fs::File,
}

/// The private receipt socket the frame named as its reply address, removed
/// when dropped.
struct ReceiptListener {
    listener: UnixListener,
    _cleanup: ReceiptSocket,
}

/// What a confirmation must correlate with: the unpredictable message id,
/// the exact prompt, and the pid the frame was written to.
struct FrameIdentity {
    message_id: String,
    prompt: String,
    pid: libc::pid_t,
}

/// Capture the transcript cursor, connect to the inbox and write the frame.
/// `sent` runs once the frame is written, before any confirmation wait.
async fn inject(
    path: &Path,
    pid: libc::pid_t,
    session_id: &str,
    prompt: &str,
    transcript: &Path,
    stages: Arc<Stages>,
    sent: impl FnOnce() + Send,
) -> Result<Injected> {
    let mut transcript_file = tokio::fs::File::open(transcript)
        .await
        .context("opening coordinator transcript for delivery confirmation")?;
    let cursor = transcript_file.seek(std::io::SeekFrom::End(0)).await?;
    let mut turn_file = tokio::fs::File::open(transcript).await?;
    turn_file.seek(std::io::SeekFrom::Start(cursor)).await?;
    let directory = path.parent().context("inbox has no parent directory")?;
    if let Some(problem) = boss_engine_utils::host::private_directory_problem(directory)? {
        bail!("coordinator inbox directory must be private and owned by the engine user ({problem})");
    }
    let mut stream = UnixStream::connect(path)
        .await
        .context("connecting to coordinator inbox")?;
    if crate::events_socket::peer_pid(&stream)? != pid {
        bail!("coordinator inbox peer does not match the live pane pid");
    }

    stages.reached("connected");
    let token = crate::engine_control::generate_token();
    let message_id = format!(
        "{}-{}-4{}-8{}-{}",
        &token[..8],
        &token[8..12],
        &token[13..16],
        &token[17..20],
        &token[20..32]
    );
    let receipt_path = directory.join(format!("{}.sock", &message_id[..8]));
    let listener = UnixListener::bind(&receipt_path)?;
    let cleanup = ReceiptSocket(receipt_path.clone());
    std::fs::set_permissions(&receipt_path, std::fs::Permissions::from_mode(0o600))?;
    let frame = json!({
        "msgV": 1,
        "msg_id": message_id,
        "uuid": message_id,
        "session_id": session_id,
        "type": "user",
        "message": { "role": "user", "content": prompt },
        "from": receipt_address(&receipt_path)?,
        "priority": "now",
    });
    stream.write_all(format!("{frame}\n").as_bytes()).await?;
    stages.reached("frame_written");
    sent();
    Ok(Injected {
        transcript: TranscriptCursors {
            confirmation: transcript_file,
            turn: turn_file,
        },
        stream,
        receipt: ReceiptListener {
            listener,
            _cleanup: cleanup,
        },
        frame: FrameIdentity {
            message_id,
            prompt: prompt.to_owned(),
            pid,
        },
        stages,
    })
}

impl Injected {
    /// Wait for the coordinator to take the frame as input: a correlated
    /// transcript record or a `delivered` receipt. Only an explicit,
    /// correlated non-delivery receipt fails.
    async fn confirm(self) -> Result<TurnObserver> {
        let Injected {
            transcript:
                TranscriptCursors {
                    confirmation: transcript_file,
                    turn: turn_file,
                },
            mut stream,
            receipt: ReceiptListener { listener, _cleanup },
            frame:
                FrameIdentity {
                    message_id,
                    prompt,
                    pid,
                },
            stages,
        } = self;
        // Match Claude's macOS transport: immediate half-close can lose the last frame.
        #[cfg(target_os = "macos")]
        tokio::time::sleep(Duration::from_millis(150)).await;
        // The receiver may close after consuming the newline-framed message.
        // A closed write half is harmless; confirmation below still decides success.
        if let Err(error) = stream.shutdown().await
            && error.kind() != std::io::ErrorKind::NotConnected
        {
            return Err(error).context("closing the coordinator inbox write half");
        }
        tokio::select! {
            result = wait_for_input_record(transcript_file, &message_id, &prompt) => { stages.reached(if result.is_ok() { "transcript_confirmed" } else { "transcript_failed" }); result },
            result = wait_for_receipt(listener, pid, &message_id) => { stages.reached(if result.is_ok() { "receipt_confirmed" } else { "receipt_failed" }); result },
        }?;
        Ok(TurnObserver {
            file: turn_file,
            message_id,
        })
    }
}

/// Resolves once a matching record is appended.
async fn wait_for_input_record(file: tokio::fs::File, message_id: &str, prompt: &str) -> Result<()> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        reader.read_until(b'\n', &mut line).await?;
        if line.last() == Some(&b'\n') {
            if let Ok(value) = serde_json::from_slice::<Value>(&line)
                && input_record_matches(&value, message_id, prompt)
            {
                return Ok(());
            }
            line.clear();
        } else {
            // EOF can split an append. Retain the partial record for the next read.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Waits for a correlated terminal receipt. `held` is pending, not failure:
/// the coordinator may release a message at its next input boundary, and the
/// transcript or a later `delivered` receipt decides. Stray connections and
/// unparseable lines are skipped; only an explicit, correlated non-delivery
/// status fails.
async fn wait_for_receipt(listener: UnixListener, pid: libc::pid_t, message_id: &str) -> Result<()> {
    loop {
        let Ok((receipt, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        // On macOS LOCAL_PEERPID may be unavailable after the sender closes
        // its one-shot connection. The private callback socket and correlated,
        // unpredictable message ID still authenticate that receipt. Reject a
        // positively identified different process, but do not require the
        // coordinator to keep its connection open until our accept runs.
        if crate::events_socket::peer_pid(&receipt).is_ok_and(|receipt_pid| receipt_pid != pid) {
            continue;
        }
        let mut lines = BufReader::new(receipt).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value["action"] != "peer_message_status" || value["orig_msg_id"] != message_id {
                continue;
            }
            match value["status"].as_str() {
                Some("delivered") => return Ok(()),
                Some("denied" | "expired" | "refused" | "dropped") => {
                    bail!("coordinator prompt was not delivered: {}", value["status"])
                }
                _ => continue,
            }
        }
    }
}

fn input_record_matches(value: &Value, message_id: &str, prompt: &str) -> bool {
    let content = value["message"]["content"].as_str().unwrap_or_default();
    // Claude adds its peer-message attribution to the stored input. Match the
    // complete prompt at that boundary, never an arbitrary substring or draft.
    let attributed = value["origin"]["kind"] == "peer"
        && value["origin"]["msg_id"] == message_id
        && content.starts_with(&format!("Another Claude session sent a message:\n{prompt}\n\n"));
    // Older Claude releases store the input under the frame's message id;
    // newer ones assign their own uuid and carry the id only in `origin`.
    value["type"] == "user" && ((value["uuid"] == message_id && content == prompt) || attributed)
}

#[cfg(test)]
mod effort_tests {
    use super::*;

    #[test]
    fn terminal_launch_command_adds_effort_only_when_non_default() {
        let default_cmd = coordinator_launch_command("claude", "opus", None, None);
        assert!(!default_cmd.contains("--effort"), "{default_cmd}");
        assert!(default_cmd.contains("--permission-mode auto"), "{default_cmd}");

        let explicit_default = coordinator_launch_command("claude", "opus", Some("default"), None);
        assert_eq!(explicit_default, default_cmd);

        let high_cmd = coordinator_launch_command("claude", "sonnet", Some("high"), None);
        assert!(
            high_cmd.contains("--model 'sonnet' --effort 'high' --permission-mode auto"),
            "{high_cmd}"
        );
    }

    #[test]
    fn inline_settings_json_adds_effort_level_only_when_non_default() {
        assert_eq!(
            coordinator_inline_settings_json(None, None).unwrap(),
            COORDINATOR_INBOUND_SETTINGS
        );
        assert_eq!(
            coordinator_inline_settings_json(None, Some("default")).unwrap(),
            COORDINATOR_INBOUND_SETTINGS
        );
        let raw = coordinator_inline_settings_json(None, Some("xhigh")).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["crossSessionInbound"], "accept");
        assert_eq!(val["effortLevel"], "xhigh");

        let req = super::super::chat_backend::build_session_new_request(2, Path::new("/tmp"), Some(&raw)).unwrap();
        assert_eq!(
            req.pointer("/params/_meta/claudeCode/options/allowDangerouslySkipPermissions"),
            Some(&json!(false))
        );
        assert_eq!(
            req.pointer("/params/_meta/claudeCode/options/settingSources"),
            Some(&json!(["user", "project", "local"]))
        );
        assert_eq!(
            req.pointer("/params/_meta/claudeCode/options/settings/effortLevel"),
            Some(&json!("xhigh"))
        );
    }

    #[test]
    fn coordinator_launch_paths_carry_no_worker_policy_pre_tool_use_hooks() {
        let guard_marker = boss_engine_driver::github_repo_admin_guard::GUARD_MARKER;

        for effort in [None, Some("default"), Some("high")] {
            let cmd = coordinator_launch_command("claude", "opus", effort, None);
            assert!(
                !cmd.contains("PreToolUse"),
                "coordinator terminal launch must not install PreToolUse hooks: {cmd}"
            );
            assert!(
                !cmd.contains(guard_marker),
                "coordinator terminal launch must not install github_repo_admin_guard: {cmd}"
            );

            let inline_raw = coordinator_inline_settings_json(None, effort).unwrap();
            let inline_val: Value = serde_json::from_str(&inline_raw).unwrap();
            assert!(
                inline_val.get("hooks").is_none(),
                "coordinator inline settings must carry no hooks: {inline_raw}"
            );
            assert!(
                !inline_raw.contains("PreToolUse") && !inline_raw.contains(guard_marker),
                "coordinator inline settings must not carry worker-policy guards: {inline_raw}"
            );

            for settings_arg in [None, Some(inline_raw.as_str())] {
                let req =
                    super::super::chat_backend::build_session_new_request(1, Path::new("/tmp"), settings_arg).unwrap();
                assert!(
                    req.pointer("/params/_meta/claudeCode/options/settings/hooks").is_none(),
                    "coordinator ACP session/new must carry no hooks: {req}"
                );
                let serialized = req.to_string();
                assert!(
                    !serialized.contains("PreToolUse") && !serialized.contains(guard_marker),
                    "coordinator ACP session/new must not carry worker-policy guards: {serialized}"
                );
            }
        }
    }
}
