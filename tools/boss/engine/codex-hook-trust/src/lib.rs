//! Codex hook-trust provisioning and the per-run guardrail arming gate.
//!
//! # Why this exists
//!
//! Codex carries Boss's command guardrails on Claude-wire-compatible
//! `PreToolUse` hooks (design decision: operator chose hook-based
//! `ToolUseInterception` over a `PATH`-shim rewrite for the Codex driver).
//! Those hooks fail **open and silently** when untrusted: an untrusted or
//! misconfigured hook is skipped with no stream event, no log line, and no
//! error. Boss regenerates per-run `CODEX_HOME` config every dispatch, so a
//! stale or missing `[hooks.state.<key>].trusted_hash` would disarm every
//! guardrail with nothing to observe.
//!
//! `--dangerously-bypass-hook-trust` is **not** an acceptable answer: it also
//! trusts project-local `.codex/` hooks from the repository under work, which
//! in Boss's threat model is attacker-controllable content.
//!
//! This crate is the gate that makes the chosen mechanism honest:
//!
//! 1. Compute Codex's `trusted_hash` over the exact hook identity Codex uses
//!    (event + matcher + normalized command handler).
//! 2. Hash the guard **executable contents** Boss is about to arm (Codex's
//!    own hash does not cover file bytes — only the command string).
//! 3. Stamp `[hooks.state]` into the worker's `config.toml`.
//! 4. **Observe** arming via `codex app-server` `hooks/list` — every required
//!    hook must report `trustStatus = trusted`, `enabled = true`, and a
//!    matching `currentHash`. Silence, missing hooks, disabled hooks, or
//!    `untrusted`/`modified` refuse the worker. Observation is wall-clock
//!    bounded; a hung app-server is treated as refuse, not a hang.
//!
//! Missing, stale, or unobservable attestation → refuse. Silence is not
//! success.
//!
//! # Trusted-hash inputs (codex-cli 0.145.0, verified live)
//!
//! Codex computes `current_hash` in `command_hook_hash` as:
//!
//! ```text
//! NormalizedHookIdentity {
//!   event_name: <snake_case event label>,  // e.g. "pre_tool_use"
//!   matcher: Option<String>,               // omitted when None
//!   hooks: [ HookHandlerConfig::Command {
//!     type: "command",
//!     command: <string as configured>,
//!     timeout: <u64, default 600 for non-SessionEnd>,
//!     async: <bool>,
//!     // statusMessage / additionalContextLimit omitted when None
//!     // commandWindows forced to None before hashing
//!   } ]
//! }
//! → serialize to TOML value → JSON → canonical (sorted-key) JSON
//! → sha256 hex → "sha256:{hex}"
//! ```
//!
//! The state key is `{absolute_config_path}:{event_label}:{group_idx}:{handler_idx}`.
//! Paths must be the same absolute form Codex resolves (on macOS, the
//! realpath under `/private/...`).
//!
//! Evidence: `tools/boss/docs/investigations/codex-hook-trust-provisioning-2026-07-26.md`.
//!
//! # What this crate does *not* do
//!
//! - Write the hook *definitions* themselves (that is `CodexDriver` spawn
//!   provisioning). Callers write `[[hooks.*]]` first, then call the gate.
//! - Use `--dangerously-bypass-hook-trust`. Ever.
//! - Claim a hook *ran* during the worker turn — that remains a runtime
//!   concern (SessionStart marker / deny path). The gate proves the trust
//!   record is armed so Codex *will* invoke the configured handlers.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use app_server::{AppServer, ClientInfo, Error as AppServerError};

/// Wall-clock budget for a live `codex app-server` `hooks/list` observation.
///
/// A hung or stalled app-server must not block worker dispatch forever.
/// Exceeding this budget is [`TrustGateError::ObservationFailed`] (refuse).
pub const OBSERVE_TIMEOUT: Duration = Duration::from_secs(10);

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use sha2::{Digest, Sha256};

mod stderr_tail;

#[cfg(test)]
mod tests;

// ── Hook event labels (match codex_hooks::hook_event_key_label) ─────────────

/// Codex hook event names Boss may wire. Labels match the snake_case keys
/// Codex uses in `trusted_hash` identity and state keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    PreToolUse,
    PermissionRequest,
    PostToolUse,
    PreCompact,
    PostCompact,
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    SubagentStart,
    SubagentStop,
    Stop,
}

impl HookEvent {
    /// Snake-case label used in hash identity and state keys.
    pub fn key_label(self) -> &'static str {
        match self {
            Self::PreToolUse => "pre_tool_use",
            Self::PermissionRequest => "permission_request",
            Self::PostToolUse => "post_tool_use",
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::SubagentStart => "subagent_start",
            Self::SubagentStop => "subagent_stop",
            Self::Stop => "stop",
        }
    }

    /// Default command-hook timeout Codex applies during discovery.
    ///
    /// SessionEnd defaults to 1s (capped at 3s); every other event defaults
    /// to 600s. The normalized identity always includes an explicit timeout,
    /// so stamping must use the same default Codex will when the config
    /// omits `timeout`.
    pub fn default_timeout_sec(self) -> u64 {
        match self {
            Self::SessionEnd => 1,
            _ => 600,
        }
    }
}

// ── Spec / request ──────────────────────────────────────────────────────────

/// One command hook Boss intends to arm for a Codex worker run.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CommandHookSpec {
    pub event: HookEvent,
    /// Tool matcher (e.g. `".*"` for PreToolUse). `None` omits the field
    /// from the hash identity, matching Codex when the config has no matcher.
    pub matcher: Option<String>,
    /// Absolute path of the command Codex will execute. Must resolve to the
    /// same realpath that ends up in the worker `config.toml`.
    pub command: PathBuf,
    /// Explicit timeout. `None` uses [`HookEvent::default_timeout_sec`].
    pub timeout_sec: Option<u64>,
    #[builder(default)]
    pub async_hook: bool,
    /// Indices in the TOML `[[hooks.<Event>]]` / `hooks` arrays — part of the
    /// state key Codex looks up.
    #[builder(default)]
    pub group_index: usize,
    #[builder(default)]
    pub handler_index: usize,
    /// When true (guardrail hooks), the command path must exist, be a regular
    /// file, and be executable; its content SHA-256 is bound into the
    /// attestation. SessionStart arming probes may set this false if they
    /// only need trust status, not content binding.
    #[builder(default = true)]
    pub require_guard_executable: bool,
}

/// Inputs for one per-run arming attempt.
#[derive(Debug, Clone, bon::Builder)]
pub struct ArmRequest {
    /// Per-worker `CODEX_HOME`. Must already contain `config.toml` with the
    /// hook *definitions* written; this gate only stamps `[hooks.state]`.
    pub codex_home: PathBuf,
    /// Absolute path of the user-layer config file that declares the hooks
    /// (almost always `{codex_home}/config.toml`). Used as the state-key
    /// prefix — must match the path Codex resolves for that layer.
    pub config_path: PathBuf,
    /// Working directory for `hooks/list` observation (a git repo; Codex
    /// discovers project layers relative to cwd).
    pub cwd: PathBuf,
    pub hooks: Vec<CommandHookSpec>,
    /// `codex` binary used for live observation. Never invoked with
    /// `--dangerously-bypass-hook-trust`.
    pub codex_bin: PathBuf,
    /// Wall-clock deadline for the live `hooks/list` observation.
    /// `None` uses [`OBSERVE_TIMEOUT`].
    pub observe_timeout: Option<Duration>,
}

// ── Attestation ─────────────────────────────────────────────────────────────

/// Per-hook row inside a successful attestation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct HookAttestationEntry {
    /// Codex state key: `{config_path}:{event}:{group}:{handler}`.
    pub key: String,
    pub event: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// Value stamped into `[hooks.state."<key>"].trusted_hash`.
    pub trusted_hash: String,
    /// SHA-256 of the guard executable bytes (`sha256:{hex}`), when
    /// `require_guard_executable` was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_content_sha256: Option<String>,
    /// Live `trustStatus` observed after stamping (must be `trusted`).
    pub observed_trust_status: String,
}

/// How arming was proven — not inferred from silence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservationProof {
    /// `hooks/list` returned an entry for every required hook with
    /// `trustStatus = "trusted"`, `enabled = true`, and `currentHash` equal
    /// to the stamped hash.
    HooksList {
        /// codex-cli version string when available.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        codex_version: Option<String>,
    },
}

/// Proof that Codex hook guardrails are armed for this run.
///
/// Serialize to disk next to the run for audit; re-check with
/// [`verify_attestation`] before treating a prior arming as still valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookTrustAttestation {
    pub codex_home: String,
    pub config_path: String,
    pub generated_at_unix: u64,
    pub hooks: Vec<HookAttestationEntry>,
    pub observation: ObservationProof,
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// Why the per-run gate refused to arm (and therefore refused the worker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustGateError {
    /// `config.toml` is missing or unreadable.
    ConfigMissing { path: PathBuf, detail: String },
    /// No hooks were supplied — arming nothing is not success.
    NoHooksConfigured,
    /// Guard executable path does not exist or is not a file.
    GuardExecutableMissing { path: PathBuf },
    /// Guard path exists but is not executable by the current user.
    GuardExecutableNotExecutable { path: PathBuf },
    /// Failed to read or hash guard bytes.
    GuardExecutableUnreadable { path: PathBuf, detail: String },
    /// Failed to write `[hooks.state]` back to config.
    ConfigWriteFailed { path: PathBuf, detail: String },
    /// Live observation could not be obtained (spawn failure, RPC error,
    /// empty response). Silence is not success.
    ObservationFailed { detail: String },
    /// A required hook was absent from `hooks/list` after stamping.
    HookNotListed { key: String },
    /// `hooks/list` reported `enabled = false` for a required hook.
    HookNotEnabled { key: String },
    /// `hooks/list` reported a trust status other than `trusted`.
    HookNotTrusted {
        key: String,
        status: String,
        current_hash: String,
        stamped_hash: String,
    },
    /// Observed `currentHash` disagrees with the hash we stamped.
    HashMismatch {
        key: String,
        stamped: String,
        observed: String,
    },
    /// Attestation re-check failed: content or config hash went stale.
    AttestationStale { detail: String },
    /// Attestation re-check failed: required entry missing.
    AttestationIncomplete { detail: String },
    /// A post-observation refusal annotated with what Codex itself reported
    /// (hooks/list errors, configWarnings, stderr). The gate's decision is the
    /// wrapped `cause`; `context` is display-only.
    WithCodexContext {
        cause: Box<TrustGateError>,
        context: String,
    },
}

impl std::fmt::Display for TrustGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConfigMissing { path, detail } => {
                write!(
                    f,
                    "Codex hook-trust gate: config missing or unreadable at {}: {detail}",
                    path.display()
                )
            }
            Self::NoHooksConfigured => {
                write!(
                    f,
                    "Codex hook-trust gate: no hooks configured — refusing to dispatch \
                     (arming nothing is not success)"
                )
            }
            Self::GuardExecutableMissing { path } => {
                write!(
                    f,
                    "Codex hook-trust gate: guard executable missing at {} — refusing worker",
                    path.display()
                )
            }
            Self::GuardExecutableNotExecutable { path } => {
                write!(
                    f,
                    "Codex hook-trust gate: guard at {} is not executable — refusing worker",
                    path.display()
                )
            }
            Self::GuardExecutableUnreadable { path, detail } => {
                write!(
                    f,
                    "Codex hook-trust gate: cannot read guard at {}: {detail}",
                    path.display()
                )
            }
            Self::ConfigWriteFailed { path, detail } => {
                write!(
                    f,
                    "Codex hook-trust gate: failed to stamp trust into {}: {detail}",
                    path.display()
                )
            }
            Self::ObservationFailed { detail } => {
                write!(
                    f,
                    "Codex hook-trust gate: could not observe hook trust status ({detail}) — \
                     silence is not success; refusing worker"
                )
            }
            Self::HookNotListed { key } => {
                write!(
                    f,
                    "Codex hook-trust gate: required hook key `{key}` not listed by hooks/list \
                     after stamping — refusing worker"
                )
            }
            Self::HookNotEnabled { key } => {
                write!(
                    f,
                    "Codex hook-trust gate: required hook key `{key}` is listed but enabled=false \
                     — refusing worker"
                )
            }
            Self::HookNotTrusted {
                key,
                status,
                current_hash,
                stamped_hash,
            } => {
                write!(
                    f,
                    "Codex hook-trust gate: hook `{key}` trustStatus={status} \
                     (currentHash={current_hash}, stamped={stamped_hash}) — refusing worker"
                )
            }
            Self::HashMismatch { key, stamped, observed } => {
                write!(
                    f,
                    "Codex hook-trust gate: hash mismatch for `{key}`: stamped={stamped} \
                     observed={observed} — refusing worker"
                )
            }
            Self::AttestationStale { detail } => {
                write!(f, "Codex hook-trust gate: attestation stale: {detail}")
            }
            Self::AttestationIncomplete { detail } => {
                write!(f, "Codex hook-trust gate: attestation incomplete: {detail}")
            }
            Self::WithCodexContext { cause, context } => write!(f, "{cause}; {context}"),
        }
    }
}

impl std::error::Error for TrustGateError {}

// ── Hashing (mirrors codex_config::version_for_toml + command_hook_hash) ────

/// SHA-256 of arbitrary bytes as `sha256:{lowercase_hex}`.
pub fn sha256_hex_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let hex = digest.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!("sha256:{hex}")
}

/// Canonical-JSON SHA-256 used by Codex for config fingerprints and hook trust.
///
/// Object keys are sorted recursively; the serialized form uses compact
/// separators and no leading/trailing whitespace — matching
/// `serde_json::to_vec` over the sorted tree.
pub fn version_for_json(value: &JsonValue) -> String {
    let canonical = canonical_json(value);
    let serialized = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex_prefixed(&serialized)
}

fn canonical_json(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(map) => {
            let mut sorted = JsonMap::new();
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                if let Some(val) = map.get(&key) {
                    sorted.insert(key, canonical_json(val));
                }
            }
            JsonValue::Object(sorted)
        }
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

/// Compute Codex's `current_hash` / `trusted_hash` for one command hook.
///
/// `command` must be the exact string that will appear in config (resolved
/// absolute path). `timeout_sec` must be the timeout Codex will normalize to
/// (use [`HookEvent::default_timeout_sec`] when the config omits it).
pub fn command_hook_trusted_hash(
    event: HookEvent,
    command: &str,
    matcher: Option<&str>,
    timeout_sec: u64,
    async_hook: bool,
) -> String {
    // Shape matches NormalizedHookIdentity + HookHandlerConfig::Command after
    // Codex forces command_windows = None and drops default additionalContextLimit.
    let mut handler = JsonMap::new();
    handler.insert("type".into(), JsonValue::String("command".into()));
    handler.insert("command".into(), JsonValue::String(command.into()));
    handler.insert("timeout".into(), JsonValue::Number(timeout_sec.into()));
    handler.insert("async".into(), JsonValue::Bool(async_hook));

    let mut identity = JsonMap::new();
    identity.insert("event_name".into(), JsonValue::String(event.key_label().into()));
    if let Some(m) = matcher {
        identity.insert("matcher".into(), JsonValue::String(m.into()));
    }
    identity.insert("hooks".into(), JsonValue::Array(vec![JsonValue::Object(handler)]));

    version_for_json(&JsonValue::Object(identity))
}

/// Build the `[hooks.state]` key Codex looks up for a handler.
///
/// `config_path` must be the absolute path string of the layer file (same
/// realpath Codex reports as `sourcePath` / key prefix).
pub fn hook_state_key(config_path: &Path, event: HookEvent, group_index: usize, handler_index: usize) -> String {
    format!(
        "{}:{}:{group_index}:{handler_index}",
        config_path.display(),
        event.key_label()
    )
}

// ── Path / guard helpers ────────────────────────────────────────────────────

/// Resolve `path` to the absolute form Codex uses in keys and command strings.
///
/// Prefer `canonicalize` when the path exists so macOS `/var` → `/private/var`
/// matches Codex's `AbsolutePathBuf` resolution.
pub fn resolve_absolute(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn content_sha256_of_file(path: &Path) -> Result<String, TrustGateError> {
    let bytes = fs::read(path).map_err(|err| TrustGateError::GuardExecutableUnreadable {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    Ok(sha256_hex_prefixed(&bytes))
}

fn ensure_guard_executable(path: &Path) -> Result<String, TrustGateError> {
    let meta = fs::metadata(path).map_err(|_| TrustGateError::GuardExecutableMissing {
        path: path.to_path_buf(),
    })?;
    if !meta.is_file() {
        return Err(TrustGateError::GuardExecutableMissing {
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(TrustGateError::GuardExecutableNotExecutable {
                path: path.to_path_buf(),
            });
        }
    }
    content_sha256_of_file(path)
}

// ── Config stamping ─────────────────────────────────────────────────────────

/// Stamp `trusted_hash` entries into `config_path`'s `[hooks.state]` tables.
///
/// Surgical text edit (not full re-serialize): Boss-owned per-run configs use
/// `[[hooks.*]]` array-of-tables grammar that must stay byte-stable for the
/// command strings already written; a round-trip through `toml::Value` is
/// unnecessary and fragile for that shape.
///
/// **Internal write step only.** This does not observe arming and is not an
/// attestation — callers must go through [`arm_and_attest`] /
/// [`arm_and_attest_with_observer`], which stamp then verify via `hooks/list`.
/// Kept private so it cannot be mistaken for a public proof API.
fn stamp_hook_trust(config_path: &Path, hooks: &[CommandHookSpec]) -> Result<Vec<(String, String)>, TrustGateError> {
    if hooks.is_empty() {
        return Err(TrustGateError::NoHooksConfigured);
    }

    let config_path = resolve_absolute(config_path);
    let raw = fs::read_to_string(&config_path).map_err(|err| TrustGateError::ConfigMissing {
        path: config_path.clone(),
        detail: err.to_string(),
    })?;

    let mut stamped = Vec::with_capacity(hooks.len());
    for hook in hooks {
        let command = resolve_absolute(&hook.command);
        let command_str = command.to_string_lossy().into_owned();
        let timeout = hook.timeout_sec.unwrap_or_else(|| hook.event.default_timeout_sec());
        let hash = command_hook_trusted_hash(
            hook.event,
            &command_str,
            hook.matcher.as_deref(),
            timeout,
            hook.async_hook,
        );
        let key = hook_state_key(&config_path, hook.event, hook.group_index, hook.handler_index);
        stamped.push((key, hash));
    }

    let without_state = strip_hooks_state_tables(&raw);
    let mut out = without_state;
    if !out.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out.push('\n');
    for (key, hash) in &stamped {
        // Quote the key — it always contains path separators and colons.
        let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
        out.push_str(&format!("[hooks.state.\"{escaped}\"]\n"));
        out.push_str(&format!("trusted_hash = \"{hash}\"\n\n"));
    }

    fs::write(&config_path, out).map_err(|err| TrustGateError::ConfigWriteFailed {
        path: config_path.clone(),
        detail: err.to_string(),
    })?;

    Ok(stamped)
}

/// Drop any existing `[hooks.state]` / `[hooks.state."…"]` tables so a re-stamp
/// replaces rather than duplicates.
fn strip_hooks_state_tables(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut skipping = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            // Enter skip mode for any hooks.state table header.
            let is_state = trimmed.starts_with("[hooks.state.")
                || trimmed.starts_with("[hooks.state]")
                || trimmed.starts_with("[hooks.state ");
            skipping = is_state;
            if skipping {
                continue;
            }
        }
        if skipping {
            // Skip body lines of the state table (assignments / blanks until
            // the next header). Blank lines inside the table are skipped too.
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.contains('=') {
                continue;
            }
            // Unknown content — stop skipping and keep the line.
            skipping = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

// ── Observation ─────────────────────────────────────────────────────────────

/// One hook row from a live `hooks/list` observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedHook {
    pub key: String,
    pub trust_status: String,
    pub current_hash: String,
    pub enabled: bool,
}

/// Pluggable observer so unit tests can prove refuse paths without spawning
/// Codex. Production uses [`CodexAppServerObserver`].
pub trait TrustObserver {
    fn observe_hooks(&self, codex_home: &Path, cwd: &Path) -> Result<Vec<ObservedHook>, TrustGateError>;

    /// Like [`Self::observe_hooks`], but also carries Codex's own diagnostics
    /// (hooks/list errors, configWarnings, stderr) so the gate can attach them
    /// to any later refusal. Observers with no diagnostics keep the default.
    fn observe(&self, codex_home: &Path, cwd: &Path) -> Result<Observation, TrustGateError> {
        self.observe_hooks(codex_home, cwd).map(|hooks| Observation {
            hooks,
            diagnostics: None,
        })
    }
}

/// Parsed `hooks/list` rows plus the Codex-reported cause text, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub hooks: Vec<ObservedHook>,
    pub diagnostics: Option<String>,
}

/// Live observer: `codex app-server` over stdio, `hooks/list` RPC.
///
/// Never passes `--dangerously-bypass-hook-trust`.
///
/// Observation defaults to [`OBSERVE_TIMEOUT`] and is hard-capped by `timeout`.
/// A hung `read_line` is not a silent success — the child is killed and the gate
/// refuses. Stderr is drained on a background thread into a bounded tail so a
/// chatty app-server cannot deadlock the pipe; the tail is attached to the
/// refusal.
#[derive(Debug, Clone)]
pub struct CodexAppServerObserver {
    pub codex_bin: PathBuf,
    /// Wall-clock deadline for the `hooks/list` session.
    pub timeout: Duration,
}

impl CodexAppServerObserver {
    /// Build an observer with the production [`OBSERVE_TIMEOUT`] deadline.
    pub fn new(codex_bin: impl Into<PathBuf>) -> Self {
        Self {
            codex_bin: codex_bin.into(),
            timeout: OBSERVE_TIMEOUT,
        }
    }

    /// Override the observation wall-clock deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl TrustObserver for CodexAppServerObserver {
    fn observe_hooks(&self, codex_home: &Path, cwd: &Path) -> Result<Vec<ObservedHook>, TrustGateError> {
        self.observe(codex_home, cwd).map(|observation| observation.hooks)
    }

    fn observe(&self, codex_home: &Path, cwd: &Path) -> Result<Observation, TrustGateError> {
        // Shared client: spawn + initialize + notifications/initialized +
        // method, under self.timeout, then kill/reap. Never passes a
        // bypass-hook-trust flag or env.
        let session = AppServer {
            program: self.codex_bin.clone(),
            extra_env: vec![("CODEX_HOME".into(), codex_home.display().to_string())],
            cwd: Some(cwd.to_path_buf()),
            client_info: ClientInfo {
                name: "boss-codex-hook-trust".into(),
                title: None,
                version: "0".into(),
            },
            timeout: self.timeout,
        }
        .request_session("hooks/list", serde_json::json!({}))
        .map_err(|err| TrustGateError::ObservationFailed {
            detail: err.to_string(),
        })?;
        parse_observation(
            &serde_json::json!({ "result": session.result }),
            &session.config_warnings,
            &session.stderr_tail,
        )
    }
}

#[cfg(test)]
fn parse_hooks_list_response(resp: &JsonValue) -> Result<Vec<ObservedHook>, TrustGateError> {
    parse_hooks_list_response_with_reports(resp, &[], "")
}

#[cfg(test)]
fn parse_hooks_list_response_with_reports(
    resp: &JsonValue,
    extra_reports: &[String],
    stderr_tail: &str,
) -> Result<Vec<ObservedHook>, TrustGateError> {
    parse_observation(resp, extra_reports, stderr_tail).map(|observation| observation.hooks)
}

fn parse_observation(
    resp: &JsonValue,
    extra_reports: &[String],
    stderr_tail: &str,
) -> Result<Observation, TrustGateError> {
    let mut reports = Vec::new();
    for extra in extra_reports {
        push_unique_report(&mut reports, extra);
    }

    let result = resp.get("result").ok_or_else(|| TrustGateError::ObservationFailed {
        detail: extend_observation_detail(
            format!("hooks/list response missing result: {resp}"),
            &reports,
            stderr_tail,
        ),
    })?;
    collect_hooks_list_reports(result, &mut reports);

    let fail = |detail: String| TrustGateError::ObservationFailed {
        detail: extend_observation_detail(detail, &reports, stderr_tail),
    };

    // Shape: { "data": [ { "cwd": "...", "hooks": [ {...}, ... ], "errors": [...] } ] }
    let data = result
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| fail("hooks/list result.data missing or not an array".into()))?;
    if data.is_empty() {
        return Err(fail("hooks/list returned empty data — silence is not success".into()));
    }
    let mut out = Vec::new();
    for group in data {
        let hooks = group
            .get("hooks")
            .and_then(|h| h.as_array())
            .ok_or_else(|| fail("hooks/list group missing hooks array".into()))?;
        for h in hooks {
            let key = h
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| fail("hook entry missing key".into()))?
                .to_string();
            let trust_status = h
                .get("trustStatus")
                .or_else(|| h.get("trust_status"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let current_hash = h
                .get("currentHash")
                .or_else(|| h.get("current_hash"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let enabled = h.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            if trust_status.is_empty() || current_hash.is_empty() {
                return Err(fail(format!(
                    "hook `{key}` missing trustStatus/currentHash — unobservable arming"
                )));
            }
            out.push(ObservedHook {
                key,
                trust_status,
                current_hash,
                enabled,
            });
        }
    }
    if out.is_empty() {
        return Err(fail(
            "hooks/list returned no hook entries — silence is not success".into(),
        ));
    }
    Ok(Observation {
        hooks: out,
        diagnostics: format_codex_reports(&reports, stderr_tail),
    })
}

fn collect_hooks_list_reports(result: &JsonValue, reports: &mut Vec<String>) {
    push_error_values(reports, result.get("errors"));
    let Some(data) = result.get("data").and_then(|d| d.as_array()) else {
        return;
    };
    for group in data {
        push_error_values(reports, group.get("errors"));
    }
}

fn push_error_values(reports: &mut Vec<String>, value: Option<&JsonValue>) {
    let Some(items) = value.and_then(|v| v.as_array()) else {
        return;
    };
    for item in items {
        if let Some(message) = item.as_str() {
            push_unique_report(reports, message);
        } else if let Some(message) = item.get("message").and_then(|m| m.as_str()) {
            push_unique_report(reports, message);
        }
    }
}

fn push_unique_report(reports: &mut Vec<String>, message: &str) {
    let message = message.trim();
    if message.is_empty() {
        return;
    }
    if reports.iter().any(|existing| existing == message) {
        return;
    }
    reports.push(message.to_string());
}

fn format_codex_reports(reports: &[String], stderr_tail: &str) -> Option<String> {
    let mut parts = Vec::new();
    if !reports.is_empty() {
        parts.push(format!("codex reported: {}", reports.join("; ")));
    }
    let stderr = display_stderr(stderr_tail);
    if !stderr.is_empty() {
        parts.push(format!("stderr: {stderr}"));
    }
    if parts.is_empty() { None } else { Some(parts.join("; ")) }
}

/// Bytes of stderr shown in a refusal. The capture buffer is larger; the
/// text that lands in spawn-aborted records and failure reasons is not.
const STDERR_DISPLAY_BYTES: usize = 2 * 1024;

/// Last [`STDERR_DISPLAY_BYTES`] of `tail` on a single line: lines are
/// joined with ` | `, and a leading partial line is dropped when the tail
/// had to be cut.
fn display_stderr(tail: &str) -> String {
    const SEPARATOR: &str = " | ";
    let joined = tail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(SEPARATOR);
    if joined.len() <= STDERR_DISPLAY_BYTES {
        return joined;
    }
    let mut start = joined.len() - STDERR_DISPLAY_BYTES;
    while !joined.is_char_boundary(start) {
        start += 1;
    }
    let shown = &joined[start..];
    match shown.find(SEPARATOR) {
        Some(at) => shown[at + SEPARATOR.len()..].to_string(),
        None => shown.to_string(),
    }
}

fn extend_observation_detail(base: String, reports: &[String], stderr_tail: &str) -> String {
    match format_codex_reports(reports, stderr_tail) {
        Some(extra) if base.is_empty() => extra,
        Some(extra) => format!("{base}; {extra}"),
        None => base,
    }
}

// ── Full gate ───────────────────────────────────────────────────────────────

/// Arm Codex hook trust for this run and produce an attestation.
///
/// Steps (fail-closed at each):
/// 1. Refuse if `hooks` is empty.
/// 2. For every `require_guard_executable` hook: require a regular executable
///    file; bind its content SHA-256 into the attestation.
/// 3. Stamp `[hooks.state.<key>].trusted_hash` for every hook.
/// 4. Observe via `observer` (`hooks/list`); every required key must report
///    `enabled = true`, `trustStatus = "trusted"`, and `currentHash` equal to
///    the stamped hash.
/// 5. Return a serializable [`HookTrustAttestation`].
///
/// Does **not** pass `--dangerously-bypass-hook-trust`.
pub fn arm_and_attest_with_observer<O: TrustObserver>(
    request: &ArmRequest,
    observer: &O,
) -> Result<HookTrustAttestation, TrustGateError> {
    if request.hooks.is_empty() {
        return Err(TrustGateError::NoHooksConfigured);
    }

    let config_path = resolve_absolute(&request.config_path);
    let codex_home = resolve_absolute(&request.codex_home);

    // 1–2. Validate guards and capture content hashes up front.
    let mut content_hashes: BTreeMap<String, Option<String>> = BTreeMap::new();
    for hook in &request.hooks {
        let command = resolve_absolute(&hook.command);
        let key = hook_state_key(&config_path, hook.event, hook.group_index, hook.handler_index);
        let content = if hook.require_guard_executable {
            Some(ensure_guard_executable(&command)?)
        } else {
            // Still require the command path to exist when it is a filesystem
            // path — a missing binary is the second silent fail-open mode.
            if !command.exists() {
                return Err(TrustGateError::GuardExecutableMissing { path: command });
            }
            None
        };
        content_hashes.insert(key, content);
    }

    // 3. Stamp trust.
    let stamped = stamp_hook_trust(&config_path, &request.hooks)?;
    let stamped_map: BTreeMap<String, String> = stamped.into_iter().collect();

    // 4. Observe — silence is not success.
    let Observation {
        hooks: observed,
        diagnostics,
    } = observer.observe(&codex_home, &request.cwd)?;
    let observed_map: BTreeMap<String, ObservedHook> = observed.into_iter().map(|h| (h.key.clone(), h)).collect();

    // Every refusal below keeps its decision; Codex's own cause rides along.
    let entries = (|| {
        let mut entries = Vec::with_capacity(request.hooks.len());
        for hook in &request.hooks {
            let command = resolve_absolute(&hook.command);
            let command_str = command.to_string_lossy().into_owned();
            let key = hook_state_key(&config_path, hook.event, hook.group_index, hook.handler_index);
            let stamped_hash = stamped_map
                .get(&key)
                .ok_or_else(|| TrustGateError::AttestationIncomplete {
                    detail: format!("stamped map missing key `{key}`"),
                })?;
            let obs = observed_map
                .get(&key)
                .ok_or_else(|| TrustGateError::HookNotListed { key: key.clone() })?;

            if !obs.enabled {
                return Err(TrustGateError::HookNotEnabled { key: key.clone() });
            }
            if !obs.trust_status.eq_ignore_ascii_case("trusted") {
                return Err(TrustGateError::HookNotTrusted {
                    key: key.clone(),
                    status: obs.trust_status.clone(),
                    current_hash: obs.current_hash.clone(),
                    stamped_hash: stamped_hash.clone(),
                });
            }
            if obs.current_hash != *stamped_hash {
                return Err(TrustGateError::HashMismatch {
                    key: key.clone(),
                    stamped: stamped_hash.clone(),
                    observed: obs.current_hash.clone(),
                });
            }

            entries.push(HookAttestationEntry {
                key: key.clone(),
                event: hook.event.key_label().to_string(),
                command: command_str,
                matcher: hook.matcher.clone(),
                trusted_hash: stamped_hash.clone(),
                guard_content_sha256: content_hashes.get(&key).cloned().flatten(),
                observed_trust_status: obs.trust_status.clone(),
            });
        }
        Ok(entries)
    })()
    .map_err(|err| match diagnostics {
        Some(context) => TrustGateError::WithCodexContext {
            cause: Box::new(err),
            context,
        },
        None => err,
    })?;

    let generated_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    Ok(HookTrustAttestation {
        codex_home: codex_home.to_string_lossy().into_owned(),
        config_path: config_path.to_string_lossy().into_owned(),
        generated_at_unix,
        hooks: entries,
        observation: ObservationProof::HooksList { codex_version: None },
    })
}

/// Production entry point: arm trust and attest via `codex app-server`.
pub fn arm_and_attest(request: &ArmRequest) -> Result<HookTrustAttestation, TrustGateError> {
    let observer = CodexAppServerObserver {
        codex_bin: request.codex_bin.clone(),
        timeout: request.observe_timeout.unwrap_or(OBSERVE_TIMEOUT),
    };
    arm_and_attest_with_observer(request, &observer)
}

/// Re-validate an attestation against current disk state without re-observing
/// Codex. Detects stale guard content or a config whose stamped hashes no
/// longer match the hook identity.
///
/// Does not call Codex; pair with a fresh [`arm_and_attest`] when live
/// observation is required again.
pub fn verify_attestation(attestation: &HookTrustAttestation, hooks: &[CommandHookSpec]) -> Result<(), TrustGateError> {
    if hooks.is_empty() {
        return Err(TrustGateError::NoHooksConfigured);
    }
    if attestation.hooks.is_empty() {
        return Err(TrustGateError::AttestationIncomplete {
            detail: "attestation carries no hook entries".into(),
        });
    }

    let config_path = resolve_absolute(Path::new(&attestation.config_path));
    let config_raw = fs::read_to_string(&config_path).map_err(|err| TrustGateError::AttestationStale {
        detail: format!("config unreadable at {}: {err}", config_path.display()),
    })?;

    let att_by_key: BTreeMap<&str, &HookAttestationEntry> =
        attestation.hooks.iter().map(|e| (e.key.as_str(), e)).collect();

    for hook in hooks {
        let command = resolve_absolute(&hook.command);
        let command_str = command.to_string_lossy().into_owned();
        let timeout = hook.timeout_sec.unwrap_or_else(|| hook.event.default_timeout_sec());
        let expected_hash = command_hook_trusted_hash(
            hook.event,
            &command_str,
            hook.matcher.as_deref(),
            timeout,
            hook.async_hook,
        );
        let key = hook_state_key(&config_path, hook.event, hook.group_index, hook.handler_index);

        let entry = att_by_key
            .get(key.as_str())
            .ok_or_else(|| TrustGateError::AttestationIncomplete {
                detail: format!("attestation missing key `{key}`"),
            })?;

        if entry.trusted_hash != expected_hash {
            return Err(TrustGateError::AttestationStale {
                detail: format!(
                    "hook identity for `{key}` changed: attestation={} recomputed={}",
                    entry.trusted_hash, expected_hash
                ),
            });
        }

        // Config must still carry the stamped hash (text scan; config is
        // Boss-owned and may use array-of-tables grammar elsewhere).
        match trusted_hash_in_config(&config_raw, &key) {
            Some(h) if h == entry.trusted_hash => {}
            Some(h) => {
                return Err(TrustGateError::AttestationStale {
                    detail: format!(
                        "config trusted_hash for `{key}` is {h}, attestation has {}",
                        entry.trusted_hash
                    ),
                });
            }
            None => {
                return Err(TrustGateError::AttestationStale {
                    detail: format!("config missing hooks.state.\"{key}\".trusted_hash"),
                });
            }
        }

        if hook.require_guard_executable {
            // Re-check existence + executable bit (not just content hash) so a
            // chmod that drops +x after arming still fails re-verify.
            let live = ensure_guard_executable(&command)?;
            match &entry.guard_content_sha256 {
                Some(bound) if bound == &live => {}
                Some(bound) => {
                    return Err(TrustGateError::AttestationStale {
                        detail: format!(
                            "guard content changed for `{}`: attestation={bound} live={live}",
                            command.display()
                        ),
                    });
                }
                None => {
                    return Err(TrustGateError::AttestationIncomplete {
                        detail: format!("attestation missing guard content hash for `{}`", command.display()),
                    });
                }
            }
        }
    }

    Ok(())
}

/// Locate `trusted_hash = "…"` under the `[hooks.state."<key>"]` table header.
fn trusted_hash_in_config(config_raw: &str, key: &str) -> Option<String> {
    let escaped = key.replace('\\', "\\\\").replace('"', "\\\"");
    let header = format!("[hooks.state.\"{escaped}\"]");
    let mut lines = config_raw.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim() != header {
            continue;
        }
        for body in lines.by_ref() {
            let t = body.trim();
            if t.starts_with('[') {
                break;
            }
            if let Some(rest) = t.strip_prefix("trusted_hash") {
                let rest = rest.trim_start();
                let rest = rest.strip_prefix('=')?.trim_start();
                let rest = rest.strip_prefix('"')?.strip_suffix('"')?;
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Read an attestation previously written by [`write_attestation_file`].
///
/// A missing or unparseable file is [`TrustGateError::AttestationStale`], not
/// an absence to shrug at: the file is written at arming time and is the only
/// record of which guards Boss believes are armed. If it is gone, Boss cannot
/// prove anything about them.
pub fn read_attestation_file(path: &Path) -> Result<HookTrustAttestation, TrustGateError> {
    let raw = fs::read_to_string(path).map_err(|err| TrustGateError::AttestationStale {
        detail: format!("attestation unreadable at {}: {err}", path.display()),
    })?;
    serde_json::from_str(&raw).map_err(|err| TrustGateError::AttestationStale {
        detail: format!("attestation unparseable at {}: {err}", path.display()),
    })
}

/// Re-check that the guard chain named by `attestation` is *still* on disk and
/// still has the bytes that were attested — without re-observing Codex.
///
/// # Why this is separate from [`verify_attestation`]
///
/// [`verify_attestation`] answers "does this attestation still describe the
/// config we armed?", which needs the caller to hold the `CommandHookSpec`
/// list. This answers the narrower question a long-lived worker needs at every
/// turn boundary — "is the thing Codex will `exec` still there, unchanged?" —
/// from the attestation alone.
///
/// # Why a re-check is needed at all
///
/// Arming happens once, at run start. Under a one-turn-per-process run that is
/// effectively the same instant as the run's only turn boundary, so "armed at
/// arming time" and "armed now" are the same statement. Under a long-lived
/// session they are hours apart, and every guard lives in a Boss-owned
/// `CODEX_HOME` under a temp root that retention reclaim and the OS both
/// delete from. Codex's hook failures are silent and fail-open, so a wrapper
/// that vanishes mid-session disarms every guardrail with nothing in Codex's
/// own stream to say so.
///
/// # What is checked
///
/// Both halves of "Codex will invoke this guard", because both can be lost
/// without a stream event:
///
/// - `$CODEX_HOME/config.toml` must still *declare* each attested hook command
///   and must still stamp that hook's `trusted_hash` under
///   `[hooks.state."<key>"]`. A config that loses either invokes no hook (or
///   skips an untrusted one) in silence, and every fresh-process turn re-reads
///   it, so this is reachable inside one run.
/// - each hook `command` must still be a regular executable file with the bytes
///   that were attested.
///
/// Not checked: the trace shim and the guard bodies *behind* each wrapper. They
/// carry their own content checks, which run inside the wrapper and fail
/// **closed** with a recorded decision — a loud failure that needs no external
/// detection.
pub fn verify_armed_chain_on_disk(attestation: &HookTrustAttestation) -> Result<(), TrustGateError> {
    if attestation.hooks.is_empty() {
        return Err(TrustGateError::AttestationIncomplete {
            detail: "attestation carries no hook entries".into(),
        });
    }

    let config_path = resolve_absolute(Path::new(&attestation.config_path));
    let config_raw = fs::read_to_string(&config_path).map_err(|err| TrustGateError::AttestationStale {
        detail: format!("config unreadable at {}: {err}", config_path.display()),
    })?;

    for entry in &attestation.hooks {
        // The hook definition itself. A `[[hooks.PreToolUse]]` block deleted
        // after arming leaves its `[hooks.state]` row behind, so the trust
        // check below cannot see it; the command path is what the block
        // carries, so its absence from the config text is the signal.
        if !config_raw.contains(&entry.command) {
            return Err(TrustGateError::AttestationStale {
                detail: format!(
                    "config at {} no longer declares hook command `{}`",
                    config_path.display(),
                    entry.command
                ),
            });
        }

        // The stamped trust record. Codex skips an untrusted hook silently, so
        // a state row that was edited or dropped disarms the guard as
        // thoroughly as deleting it (text scan; the config is Boss-owned and
        // may use array-of-tables grammar elsewhere).
        match trusted_hash_in_config(&config_raw, &entry.key) {
            Some(hash) if hash == entry.trusted_hash => {}
            Some(hash) => {
                return Err(TrustGateError::AttestationStale {
                    detail: format!(
                        "config trusted_hash for `{}` is {hash}, attestation has {}",
                        entry.key, entry.trusted_hash
                    ),
                });
            }
            None => {
                return Err(TrustGateError::AttestationStale {
                    detail: format!("config no longer stamps hooks.state.\"{}\".trusted_hash", entry.key),
                });
            }
        }

        let command = resolve_absolute(Path::new(&entry.command));
        let observed = ensure_guard_executable(&command)?;
        // Every hook Boss arms is content-bound (`require_guard_executable`),
        // so a missing hash is an attestation that cannot prove what it was
        // meant to prove. Fail closed rather than passing the entry through
        // unchecked.
        let Some(attested) = entry.guard_content_sha256.as_deref() else {
            return Err(TrustGateError::AttestationIncomplete {
                detail: format!("attestation missing guard content hash for `{}`", command.display()),
            });
        };
        if observed != attested {
            return Err(TrustGateError::AttestationStale {
                detail: format!(
                    "guard {} changed since arming (attested {attested}, on disk {observed})",
                    command.display()
                ),
            });
        }
    }
    Ok(())
}

/// Write the attestation as pretty JSON next to the run (audit trail).
pub fn write_attestation_file(path: &Path, attestation: &HookTrustAttestation) -> Result<(), TrustGateError> {
    let json = serde_json::to_string_pretty(attestation).map_err(|err| TrustGateError::ConfigWriteFailed {
        path: path.to_path_buf(),
        detail: format!("serialize attestation: {err}"),
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| TrustGateError::ConfigWriteFailed {
            path: path.to_path_buf(),
            detail: format!("create parent: {err}"),
        })?;
    }
    fs::write(path, json).map_err(|err| TrustGateError::ConfigWriteFailed {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })
}

/// Line-delimited JSON-RPC client for `codex app-server` over stdio.
///
/// Shared by the hook-trust gate and the quota probe so the handshake
/// (`--listen stdio://`, `initialize`, `notifications/initialized`, then
/// a method call) cannot drift between the two callers.
pub mod app_server {
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{ChildStdin, ChildStdout, Command, Stdio};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    /// Args that put the app-server on stdio JSON-RPC rather than a TCP socket.
    pub const APP_SERVER_ARGS: &[&str] = &["app-server", "--listen", "stdio://"];

    const ID_INITIALIZE: u64 = 1;
    const ID_REQUEST: u64 = 2;

    /// Client identity sent in the `initialize` params.
    #[derive(Debug, Clone)]
    pub struct ClientInfo {
        pub name: String,
        pub title: Option<String>,
        pub version: String,
    }

    /// How one JSON-RPC call against a freshly spawned app-server is set up.
    #[derive(Debug, Clone)]
    pub struct AppServer {
        pub program: PathBuf,
        pub extra_env: Vec<(String, String)>,
        pub cwd: Option<PathBuf>,
        pub client_info: ClientInfo,
        pub timeout: Duration,
    }

    /// Failure from spawn, the handshake, or the method call. Never contains a
    /// credential: the child reads `$CODEX_HOME/auth.json` itself.
    #[derive(Debug)]
    pub enum Error {
        NotFound {
            program: PathBuf,
        },
        Spawn {
            program: PathBuf,
            detail: String,
        },
        Io {
            detail: String,
        },
        Rpc {
            method: String,
            message: String,
        },
        Timeout {
            after: Duration,
            diagnostics: Option<String>,
        },
        Closed {
            method: String,
            diagnostics: Option<String>,
        },
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NotFound { program } => {
                    write!(f, "`{}` is not installed or not on PATH", program.display())
                }
                Self::Spawn { program, detail } => {
                    write!(f, "could not start `{} app-server`: {detail}", program.display())
                }
                Self::Io { detail } => f.write_str(detail),
                Self::Rpc { method, message } => write!(f, "codex {method} failed: {message}"),
                Self::Timeout { after, diagnostics } => match diagnostics {
                    Some(extra) => write!(f, "codex app-server timed out after {}s; {extra}", after.as_secs()),
                    None => write!(f, "codex app-server timed out after {}s", after.as_secs()),
                },
                Self::Closed { method, diagnostics } => match diagnostics {
                    Some(extra) => write!(f, "codex app-server closed without answering {method}; {extra}"),
                    None => write!(f, "codex app-server closed without answering {method}"),
                },
            }
        }
    }

    impl std::error::Error for Error {}

    /// One stdout line, classified against the id we are waiting for.
    #[derive(Debug, PartialEq, Eq)]
    pub enum ServerLine {
        Result(String),
        Error(String),
        /// `configWarning` notification. The string is Codex's details (or
        /// summary/message when details is absent).
        ConfigWarning(String),
        Other,
    }

    /// One completed app-server RPC, plus diagnostics collected during the
    /// session. Quota probes use [`AppServer::request`] and ignore these;
    /// the hook-trust gate folds them into [`super::TrustGateError`].
    #[derive(Debug, Clone)]
    pub struct Session {
        pub result: serde_json::Value,
        pub config_warnings: Vec<String>,
        pub stderr_tail: String,
    }

    /// Classify one stdout line against `awaiting_id`.
    ///
    /// The app-server interleaves unsolicited notifications with replies, so a
    /// caller cannot take the next line — it matches on `id` and ignores
    /// everything else, including non-JSON noise. `configWarning` is kept:
    /// Codex reports loader failures there (and as `hooks/list` `errors`)
    /// while still answering with `hooks: []`.
    pub fn classify_line(line: &str, awaiting_id: u64) -> ServerLine {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return ServerLine::Other;
        };
        if let Some(warning) = config_warning_text(&value) {
            return ServerLine::ConfigWarning(warning);
        }
        if value.get("id").and_then(serde_json::Value::as_u64) != Some(awaiting_id) {
            return ServerLine::Other;
        }
        if let Some(err) = value.get("error") {
            let message = err
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("app-server returned an error");
            // Truncated: an unknown-method error echoes the entire method list.
            let message: String = message.chars().take(200).collect();
            return ServerLine::Error(message);
        }
        match value.get("result") {
            Some(result) => ServerLine::Result(result.to_string()),
            None => ServerLine::Error("reply carried neither `result` nor `error`".to_owned()),
        }
    }

    fn config_warning_text(value: &serde_json::Value) -> Option<String> {
        let method = value.get("method")?.as_str()?;
        if method != "configWarning" && !method.ends_with("/configWarning") {
            return None;
        }
        let params = value.get("params")?;
        for key in ["details", "summary", "message"] {
            if let Some(text) = params
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(text.to_string());
            }
        }
        None
    }

    fn request_value(id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
    }

    fn initialize_params(info: &ClientInfo) -> serde_json::Value {
        let mut client_info = serde_json::json!({
            "name": info.name,
            "version": info.version,
        });
        if let Some(title) = &info.title {
            client_info["title"] = serde_json::Value::String(title.clone());
        }
        serde_json::json!({
            "clientInfo": client_info,
            "capabilities": {},
        })
    }

    fn initialized_notification() -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        })
    }

    fn write_rpc_line(stdin: &mut ChildStdin, msg: &serde_json::Value) -> Result<(), Error> {
        let line = serde_json::to_string(msg).map_err(|err| Error::Io {
            detail: format!("serialize RPC: {err}"),
        })?;
        writeln!(stdin, "{line}").map_err(|err| Error::Io {
            detail: format!("write RPC: {err}"),
        })?;
        stdin.flush().map_err(|err| Error::Io {
            detail: format!("flush RPC: {err}"),
        })?;
        Ok(())
    }

    fn read_until_id(
        reader: &mut impl BufRead,
        want_id: u64,
        warnings: &Mutex<Vec<String>>,
    ) -> Result<serde_json::Value, Error> {
        let mut line = String::new();
        for _ in 0..200 {
            line.clear();
            let n = reader.read_line(&mut line).map_err(|err| Error::Io {
                detail: format!("read RPC: {err}"),
            })?;
            if n == 0 {
                return Err(Error::Io {
                    detail: "app-server closed stdout before responding".into(),
                });
            }
            match classify_line(line.trim(), want_id) {
                ServerLine::Other => continue,
                ServerLine::ConfigWarning(message) => {
                    let mut warnings = warnings.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    super::push_unique_report(&mut warnings, &message);
                    continue;
                }
                ServerLine::Error(message) => {
                    return Err(Error::Rpc {
                        method: format!("id={want_id}"),
                        message,
                    });
                }
                ServerLine::Result(result) => {
                    return serde_json::from_str(&result).map_err(|err| Error::Io {
                        detail: format!("app-server result was not valid JSON: {err}"),
                    });
                }
            }
        }
        Err(Error::Io {
            detail: format!("no response for RPC id={want_id} within read bound"),
        })
    }

    fn drive_request(
        mut stdin: ChildStdin,
        stdout: ChildStdout,
        client_info: ClientInfo,
        method: String,
        params: serde_json::Value,
        warnings: &Mutex<Vec<String>>,
    ) -> Result<serde_json::Value, Error> {
        (|| {
            let mut reader = BufReader::new(stdout);
            write_rpc_line(
                &mut stdin,
                &request_value(ID_INITIALIZE, "initialize", initialize_params(&client_info)),
            )?;
            let _init = read_until_id(&mut reader, ID_INITIALIZE, warnings).map_err(|err| match err {
                Error::Rpc { message, .. } => Error::Rpc {
                    method: "initialize".into(),
                    message,
                },
                other => other,
            })?;
            write_rpc_line(&mut stdin, &initialized_notification())?;
            write_rpc_line(&mut stdin, &request_value(ID_REQUEST, &method, params))?;
            read_until_id(&mut reader, ID_REQUEST, warnings).map_err(|err| match err {
                Error::Io { detail } if detail.contains("closed stdout") => Error::Closed {
                    method,
                    diagnostics: None,
                },
                Error::Rpc { message, .. } => Error::Rpc { method, message },
                other => other,
            })
        })()
    }

    fn attach_session_diagnostics(err: Error, warnings: &[String], stderr_tail: &str) -> Error {
        let Some(extra) = super::format_codex_reports(warnings, stderr_tail) else {
            return err;
        };
        match err {
            Error::Io { detail } => Error::Io {
                detail: format!("{detail}; {extra}"),
            },
            Error::Spawn { program, detail } => Error::Spawn {
                program,
                detail: format!("{detail}; {extra}"),
            },
            Error::Rpc { method, message } => Error::Rpc {
                method,
                message: format!("{message}; {extra}"),
            },
            Error::Timeout { after, .. } => Error::Timeout {
                after,
                diagnostics: Some(extra),
            },
            Error::Closed { method, .. } => Error::Closed {
                method,
                diagnostics: Some(extra),
            },
            Error::NotFound { program } => Error::NotFound { program },
        }
    }

    struct ChildGroupGuard<F: FnOnce()> {
        child: Option<std::process::Child>,
        before_reap: Option<F>,
    }

    impl<F: FnOnce()> ChildGroupGuard<F> {
        fn child_mut(&mut self) -> Option<&mut std::process::Child> {
            self.child.as_mut()
        }

        fn kill_and_reap(&mut self) {
            if let Some(mut child) = self.child.take() {
                if let Some(before_reap) = self.before_reap.take() {
                    before_reap();
                }
                #[cfg(unix)]
                process_runner::kill_process_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl<F: FnOnce()> Drop for ChildGroupGuard<F> {
        fn drop(&mut self) {
            self.kill_and_reap();
        }
    }

    impl AppServer {
        /// Spawn `codex app-server --listen stdio://`, handshake, call `method`,
        /// then kill the child process group. Returns the JSON-RPC `result` payload.
        pub fn request(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, Error> {
            self.request_with_on_spawn(method, params, |_| {})
        }

        /// Like [`Self::request`], notifying `on_spawn` with the child's pid
        /// (also its process-group id on Unix) as soon as it is spawned.
        pub fn request_with_on_spawn(
            &self,
            method: &str,
            params: serde_json::Value,
            on_spawn: impl FnOnce(u32),
        ) -> Result<serde_json::Value, Error> {
            self.request_with_lifecycle(method, params, on_spawn, || {})
        }

        /// Like [`Self::request_with_on_spawn`], but invalidates external cancellation
        /// handles before cleanup can reap the child and release its process-group id.
        /// `before_reap` runs on every cleanup path after a successful spawn.
        pub fn request_with_lifecycle(
            &self,
            method: &str,
            params: serde_json::Value,
            on_spawn: impl FnOnce(u32),
            before_reap: impl FnOnce(),
        ) -> Result<serde_json::Value, Error> {
            self.request_session_with_lifecycle(method, params, on_spawn, before_reap)
                .map(|session| session.result)
        }

        /// Like [`Self::request`], but keeps `configWarning` notifications and
        /// a bounded stderr tail so a refusal can name Codex's actual cause.
        pub fn request_session(&self, method: &str, params: serde_json::Value) -> Result<Session, Error> {
            self.request_session_with_on_spawn(method, params, |_| {})
        }

        /// Like [`Self::request_session`], notifying `on_spawn` with the child's
        /// pid (also its process-group id on Unix) as soon as it is spawned.
        pub fn request_session_with_on_spawn(
            &self,
            method: &str,
            params: serde_json::Value,
            on_spawn: impl FnOnce(u32),
        ) -> Result<Session, Error> {
            self.request_session_with_lifecycle(method, params, on_spawn, || {})
        }

        fn request_session_with_lifecycle(
            &self,
            method: &str,
            params: serde_json::Value,
            on_spawn: impl FnOnce(u32),
            before_reap: impl FnOnce(),
        ) -> Result<Session, Error> {
            let mut command = Command::new(&self.program);
            command.args(APP_SERVER_ARGS);
            if let Some(cwd) = &self.cwd {
                command.current_dir(cwd);
            }
            for (key, value) in &self.extra_env {
                command.env(key, value);
            }
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }

            let child = match command.spawn() {
                Ok(child) => child,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::NotFound {
                        program: self.program.clone(),
                    });
                }
                Err(err) => {
                    return Err(Error::Spawn {
                        program: self.program.clone(),
                        detail: err.to_string(),
                    });
                }
            };

            let child_pid = child.id();
            let mut guard = ChildGroupGuard {
                child: Some(child),
                before_reap: Some(before_reap),
            };
            on_spawn(child_pid);

            let stdin = guard
                .child_mut()
                .and_then(|c| c.stdin.take())
                .ok_or_else(|| Error::Io {
                    detail: "app-server stdin not piped".into(),
                })?;
            let stdout = guard
                .child_mut()
                .and_then(|c| c.stdout.take())
                .ok_or_else(|| Error::Io {
                    detail: "app-server stdout not piped".into(),
                })?;
            let stderr_shared = Arc::new(Mutex::new(Vec::new()));
            let (stderr_done_tx, stderr_done_rx) = mpsc::channel();
            if let Some(stderr) = guard.child_mut().and_then(|c| c.stderr.take()) {
                let shared = Arc::clone(&stderr_shared);
                thread::spawn(move || {
                    crate::stderr_tail::drain_into(stderr, &shared, crate::stderr_tail::STDERR_TAIL_BYTES);
                    let _ = stderr_done_tx.send(());
                });
            }

            // Shared with the drive thread so warnings read before a stall
            // survive the timeout / disconnect paths.
            let warnings = Arc::new(Mutex::new(Vec::new()));
            let (tx, rx) = mpsc::channel();
            let client_info = self.client_info.clone();
            let method_owned = method.to_owned();
            let drive_warnings = Arc::clone(&warnings);
            thread::spawn(move || {
                let output = drive_request(stdin, stdout, client_info, method_owned, params, &drive_warnings);
                let _ = tx.send(output);
            });

            let driven = match rx.recv_timeout(self.timeout) {
                Ok(output) => output,
                Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Timeout {
                    after: self.timeout,
                    diagnostics: None,
                }),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Io {
                    detail: "app-server observer thread disconnected before responding".into(),
                }),
            };

            guard.kill_and_reap();
            // Even after killing the process group, a short grace avoids
            // blocking if a descendant somehow detached into another group.
            let _ = stderr_done_rx.recv_timeout(crate::stderr_tail::STDERR_DRAIN_GRACE);
            let stderr_tail = crate::stderr_tail::snapshot(&stderr_shared);
            let config_warnings = warnings.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();

            match driven {
                Ok(result) => Ok(Session {
                    result,
                    config_warnings,
                    stderr_tail,
                }),
                Err(err) => Err(attach_session_diagnostics(err, &config_warnings, &stderr_tail)),
            }
        }
    }

    /// Convenience for a one-shot call with no extra env or cwd.
    pub fn request(
        program: impl AsRef<Path>,
        client_info: ClientInfo,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, Error> {
        AppServer {
            program: program.as_ref().to_path_buf(),
            extra_env: Vec::new(),
            cwd: None,
            client_info,
            timeout,
        }
        .request(method, params)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(unix)]
        #[test]
        fn cancellation_handle_is_invalidated_before_reaping_on_explicit_cleanup_and_drop() {
            use std::os::unix::process::CommandExt;
            for explicit in [false, true] {
                let child = Command::new("/bin/sleep").arg("60").process_group(0).spawn().unwrap();
                let pid = child.id();
                let calls = std::cell::Cell::new(0);
                let mut guard = ChildGroupGuard {
                    child: Some(child),
                    before_reap: Some(|| {
                        assert!(
                            Command::new("/bin/kill")
                                .args(["-0", &pid.to_string()])
                                .status()
                                .unwrap()
                                .success()
                        );
                        calls.set(calls.get() + 1);
                    }),
                };
                if explicit {
                    guard.kill_and_reap();
                    assert_eq!(calls.get(), 1);
                }
                drop(guard);
                assert_eq!(calls.get(), 1);
            }
        }

        #[test]
        fn listen_args_put_the_server_on_stdio() {
            assert_eq!(APP_SERVER_ARGS, &["app-server", "--listen", "stdio://"]);
        }

        #[test]
        fn initialize_params_include_client_info_and_capabilities() {
            let info = ClientInfo {
                name: "boss-quota-probe".into(),
                title: Some("Boss quota probe".into()),
                version: "1.0.0".into(),
            };
            let params = initialize_params(&info);
            assert_eq!(params["clientInfo"]["name"], "boss-quota-probe");
            assert_eq!(params["clientInfo"]["title"], "Boss quota probe");
            assert_eq!(params["clientInfo"]["version"], "1.0.0");
            assert!(params.get("capabilities").is_some());
        }

        #[test]
        fn initialized_notification_has_no_id() {
            let n = initialized_notification();
            assert_eq!(n["method"], "notifications/initialized");
            assert!(n.get("id").is_none());
        }

        #[test]
        fn unsolicited_notification_is_ignored() {
            let line = r#"{"method":"remoteControl/status/changed","params":{"status":"disabled"}}"#;
            assert_eq!(classify_line(line, ID_REQUEST), ServerLine::Other);
        }

        #[test]
        fn config_warning_notification_is_captured() {
            let line = serde_json::json!({
                "method": "configWarning",
                "params": {
                    "summary": "Invalid configuration; using defaults.",
                    "details": "config defines `[permissions]` profiles but does not set `default_permissions`"
                }
            })
            .to_string();
            match classify_line(&line, ID_REQUEST) {
                ServerLine::ConfigWarning(message) => {
                    assert!(
                        message.contains("default_permissions"),
                        "expected details, got {message}"
                    );
                }
                other => panic!("expected a configWarning, got {other:?}"),
            }
        }

        #[test]
        fn config_warning_falls_back_to_summary_when_details_absent() {
            let line = r#"{"method":"configWarning","params":{"summary":"Invalid configuration; using defaults."}}"#;
            match classify_line(line, ID_INITIALIZE) {
                ServerLine::ConfigWarning(message) => {
                    assert!(message.contains("Invalid configuration"), "{message}");
                }
                other => panic!("expected a configWarning, got {other:?}"),
            }
        }

        #[test]
        fn read_until_id_collects_config_warning_emitted_before_the_result() {
            let stdout = concat!(
                r#"{"method":"configWarning","params":{"summary":"Invalid configuration; using defaults.","details":"config defines `[permissions]` profiles but does not set `default_permissions`"}}"#,
                "\n",
                r#"{"id":2,"result":{"data":[{"cwd":"/tmp","hooks":[]}]}}"#,
                "\n",
            );
            let mut reader = BufReader::new(std::io::Cursor::new(stdout));
            let warnings = Mutex::new(Vec::new());
            let result = read_until_id(&mut reader, ID_REQUEST, &warnings).expect("result");
            let warnings = warnings.into_inner().unwrap();
            assert!(
                warnings.iter().any(|w| w.contains("default_permissions")),
                "warnings={warnings:?}"
            );
            assert_eq!(result["data"][0]["hooks"], serde_json::json!([]));
        }

        #[test]
        fn initialize_reply_is_ignored_while_awaiting_the_method_reply() {
            let line = r#"{"id":1,"result":{"codexHome":"/home/x/.codex"}}"#;
            assert_eq!(classify_line(line, ID_REQUEST), ServerLine::Other);
        }

        #[test]
        fn matching_result_is_captured() {
            let line = r#"{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":5}}}}"#;
            match classify_line(line, ID_REQUEST) {
                ServerLine::Result(result) => {
                    let value: serde_json::Value = serde_json::from_str(&result).expect("json");
                    assert_eq!(
                        value
                            .pointer("/rateLimits/primary/usedPercent")
                            .and_then(|v| v.as_f64()),
                        Some(5.0)
                    );
                }
                other => panic!("expected a result, got {other:?}"),
            }
        }

        #[test]
        fn jsonrpc_error_is_surfaced_and_truncated() {
            let long = "x".repeat(500);
            let line = serde_json::json!({ "id": 2, "error": { "code": -32600, "message": long } }).to_string();
            match classify_line(&line, ID_REQUEST) {
                ServerLine::Error(message) => assert_eq!(message.chars().count(), 200),
                other => panic!("expected an error, got {other:?}"),
            }
        }

        #[test]
        fn non_json_noise_on_stdout_is_ignored() {
            assert_eq!(classify_line("warning: something", ID_REQUEST), ServerLine::Other);
        }

        #[test]
        fn missing_executable_reports_not_found() {
            let err = request(
                "/nonexistent/definitely-not-codex",
                ClientInfo {
                    name: "test".into(),
                    title: None,
                    version: "0".into(),
                },
                "account/rateLimits/read",
                serde_json::json!({}),
                Duration::from_secs(1),
            )
            .unwrap_err();
            assert!(matches!(err, Error::NotFound { .. }), "got {err:?}");
        }

        #[test]
        fn attach_session_diagnostics_preserves_timeout_and_closed_variants() {
            let warnings = vec!["invalid config".to_owned()];
            let timeout = attach_session_diagnostics(
                Error::Timeout {
                    after: Duration::from_secs(5),
                    diagnostics: None,
                },
                &warnings,
                "startup stderr",
            );
            assert!(matches!(timeout, Error::Timeout { .. }), "got {timeout:?}");
            let rendered = timeout.to_string();
            assert!(rendered.contains("timed out after 5s"), "{rendered}");
            assert!(rendered.contains("invalid config"), "{rendered}");
            assert!(rendered.contains("startup stderr"), "{rendered}");

            let closed = attach_session_diagnostics(
                Error::Closed {
                    method: "account/rateLimits/read".to_owned(),
                    diagnostics: None,
                },
                &[],
                "crash detail",
            );
            assert!(matches!(closed, Error::Closed { .. }), "got {closed:?}");
            let rendered = closed.to_string();
            assert!(rendered.contains("closed without answering"), "{rendered}");
            assert!(rendered.contains("crash detail"), "{rendered}");
        }

        #[cfg(unix)]
        #[test]
        fn timeout_kills_launcher_descendant_and_preserves_timeout_with_diagnostics() {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().expect("tempdir");
            let pid_file = dir.path().join("descendant.pid");
            let script = dir.path().join("fake-codex");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\necho 'startup warning' >&2\nsleep 60 & echo $! > '{}'\nwait\n",
                    pid_file.display()
                ),
            )
            .expect("write script");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).expect("chmod");

            let err = request(
                &script,
                ClientInfo {
                    name: "test".into(),
                    title: None,
                    version: "0".into(),
                },
                "account/rateLimits/read",
                serde_json::json!({}),
                Duration::from_millis(300),
            )
            .unwrap_err();
            assert!(matches!(err, Error::Timeout { .. }), "got {err:?}");
            assert!(err.to_string().contains("startup warning"), "{err}");

            let pid = std::fs::read_to_string(&pid_file).expect("descendant pid");
            let pid = pid.trim();
            let mut alive = true;
            for _ in 0..250 {
                let status = Command::new("/bin/kill")
                    .args(["-0", pid])
                    .stderr(Stdio::null())
                    .status()
                    .expect("kill -0");
                if !status.success() {
                    alive = false;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            assert!(!alive, "descendant {pid} survived app-server timeout");
        }
    }
}
