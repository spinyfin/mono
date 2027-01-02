//! Typed control surface for Boss's private tmux server.
//!
//! Every production command is scoped to an explicit socket beneath Boss's
//! durable state root. This avoids tmux's label-based default socket directory
//! under `/tmp`. The process runner is injectable so callers can test command
//! construction without a live tmux daemon.

mod blocking_dialog;
pub use blocking_dialog::BlockingDialogOnScreen;
mod diagnostics;
mod probe;
pub mod session_options;
mod types;

use diagnostics::{is_absent_server_stderr, is_absent_session_stderr, is_diagnostic};
pub use probe::{PaneProbe, probe_pane};

pub use boss_command_runner::{CommandOutput, CommandRunner, RealCommandRunner};
pub use boss_shell_quote::shell_quote as quote_for_shell;
pub use types::{
    DEFAULT_SEND_CHUNK_BYTES, DEFAULT_SEND_CHUNK_DELAY, DisplayField, MINIMUM_VERSION, NewSession, SERVER_LABEL,
    Session, TMUX_SPAWN_TOKEN_ENV, TmuxVersion,
};

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use tokio::time::sleep;

use crate::types::validate_value;

/// Error wrapper indicating a tmux text-delivery call failed strictly before
/// any bytes or keys were written to the target pane (for example during input
/// validation, `load-buffer`, or a pre-write blocking-dialog `capture-pane`).
/// Callers may treat the pane as untouched and safely retry.
#[derive(Debug)]
pub struct PreWriteFailure(pub anyhow::Error);

impl std::fmt::Display for PreWriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PreWriteFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

fn tag_pre_write_failure(error: anyhow::Error) -> anyhow::Error {
    if error.is::<BlockingDialogOnScreen>() || error.is::<PreWriteFailure>() {
        error
    } else {
        anyhow::Error::new(PreWriteFailure(error))
    }
}

/// Environment variable carrying the durable spawn token that identifies
/// which execution a session belongs to. The sole thing
/// [`Tmux::kill_session_verified`] trusts to decide whether a session is
/// the caller's to destroy.
const BOSS_SPAWN_TOKEN_ENV: &str = "BOSS_SPAWN_TOKEN";

/// Per-launch `BOSS_*` variables that the macOS app or an engine launcher may
/// set on `boss-engine` and that must never persist in a long-lived `tmux`
/// server's global environment across app or engine restarts.
///
/// Newly spawned `tmux` clients already strip `BOSS_*` via
/// [`RealCommandRunner::without_boss_env`], so a freshly started server never
/// captures them; [`Tmux::start_private_server`] also explicitly unsets them in
/// the server's global environment so a surviving pre-upgrade `tmux` server is
/// scrubbed in place without tearing down live sessions.
pub const PER_LAUNCH_GLOBAL_ENV_UNSETS: [&str; 17] = [
    "BOSS_APP_PID",
    "BOSS_ENGINE_STDERR_LOGGING",
    "BOSS_BIN_DIR",
    "BOSS_BIN",
    "BOSS_SOCKET_PATH",
    "BOSS_EVENTS_SOCKET",
    "BOSS_DB_PATH",
    "BOSS_ENGINE_PID_PATH",
    "BOSS_ENGINE_LOG_PATH",
    "BOSS_ENGINE_AUDIT_PATH",
    "BOSS_ENGINE_CONTROL_TOKEN_PATH",
    "BOSS_ENGINE_CMD",
    "BOSS_ENGINE_FORCE_RESTART",
    "BOSS_ENGINE_STOP_ON_EXIT",
    "BOSS_ENGINE_AUTOSTART",
    "BOSS_ENGINE_RESTART_BACKOFF_SECONDS",
    "BOSS_ENGINE_RESTART_MAX_ATTEMPTS",
];

/// Outcome of a successful [`Tmux::kill_session_verified`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillSessionOutcome {
    /// The session existed, its live token matched, and it has been
    /// destroyed.
    Killed,
    /// No session by that name exists on the private server (or it carries
    /// no `BOSS_SPAWN_TOKEN` at all) — treated as an already-completed
    /// teardown, not an error, so repeated calls stay idempotent.
    Absent,
}

/// Scope for an option set by [`Tmux::start_server_with_options`] or
/// [`Tmux::set_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionScope<'a> {
    /// An option owned by the private tmux server.
    Server,
    /// An option owned by one tmux session.
    Session(&'a str),
    /// A global default inherited by future sessions and windows.
    Global,
}

/// One option assignment in a batched [`Tmux::set_options`] invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionSetting<'a> {
    pub scope: OptionScope<'a>,
    pub option: &'a str,
    pub value: &'a str,
}

/// Failure returned by [`Tmux::kill_session_verified`].
#[derive(Debug)]
pub enum KillSessionError {
    /// A session by that name exists, but its live token does not match
    /// `expected_token`. Refused: the session currently answering to that
    /// name is not the one the caller recorded, most likely because the
    /// original session was already destroyed and the name recycled onto a
    /// different execution. Nothing was signalled or killed.
    TokenMismatch {
        session: String,
        expected: String,
        actual: String,
    },
    /// The underlying `tmux` invocation failed.
    Tmux(anyhow::Error),
}

impl std::fmt::Display for KillSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TokenMismatch {
                session,
                expected,
                actual,
            } => write!(
                formatter,
                "refusing to kill tmux session {session:?}: live token {actual:?} does not match the \
                 expected {expected:?}",
            ),
            Self::Tmux(err) => write!(formatter, "{err:#}"),
        }
    }
}

impl std::error::Error for KillSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TokenMismatch { .. } => None,
            Self::Tmux(err) => err.source(),
        }
    }
}

impl From<anyhow::Error> for KillSessionError {
    fn from(err: anyhow::Error) -> Self {
        Self::Tmux(err)
    }
}

/// Monotonic id for named paste buffers shared across all [`Tmux`] handles in
/// this process. Multi-line delivery uses a named buffer on both
/// `load-buffer` and `paste-buffer` so concurrent deliveries cannot steal each
/// other's content off tmux's unnamed buffer stack.
static PASTE_BUFFER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Absolute socket path used by command-construction tests. Production
/// callers pass a resolved path from engine config instead of reading
/// the environment here.
pub const TEST_SOCKET_PATH: &str = "/state/boss/tmux.sock";

/// The bounded diagnostic history retained in each Boss window.
pub const PRIVATE_SERVER_HISTORY_LIMIT: &str = "2000";

/// Color environment every Boss tmux session receives at creation.
///
/// Claude Code clamps chalk to 256-color whenever `$TMUX` is set, ignoring
/// `COLORTERM` and `FORCE_COLOR`. `CLAUDE_CODE_TMUX_TRUECOLOR` is the escape
/// hatch and is read at module load, so it must be present at process launch.
/// `COLORTERM=truecolor` is explicit rather than inherited because tmux 3.6a
/// injects it, while the installer supports tmux 3.2 and later. `FORCE_COLOR`
/// is deliberately omitted because the clamp overrides it and some values
/// disable a separate TERM-allowlist truecolor path.
pub fn insert_color_environment(environment: &mut BTreeMap<String, String>) {
    environment.insert("CLAUDE_CODE_TMUX_TRUECOLOR".to_owned(), "1".to_owned());
    environment.insert("COLORTERM".to_owned(), "truecolor".to_owned());
}

/// Operator-facing command prefix for a tmux server addressed by a socket path.
///
/// This intentionally does not resolve a tmux binary: callers that only
/// display a socket-addressed command should not need executable discovery.
pub fn operator_prefix_for_socket(path: &Path) -> String {
    format!("tmux -S {}", quote_for_shell(&path.display().to_string()))
}

#[derive(Clone)]
enum ServerAddress {
    /// Pre-move private server addressed with `tmux -L boss`. Production
    /// reaches this only through [`Tmux::for_legacy_label_server`] so a
    /// boot-time drain can still see sessions that survived the socket
    /// move. New sessions never use it.
    Label,
    Socket(PathBuf),
}

/// Handle for one resolved tmux executable and Boss's private server.
#[derive(Clone)]
pub struct Tmux {
    blocking_dialog_markers: Vec<String>,
    program: PathBuf,
    runner: Arc<dyn CommandRunner>,
    server: ServerAddress,
    /// Memoized result of [`Self::version`]. The resolved executable's
    /// version cannot change under a running server, so callers that probe
    /// it per-spawn (e.g. gating `source-file -t`) don't each fork `tmux -V`.
    version: tokio::sync::OnceCell<TmuxVersion>,
}

impl std::fmt::Debug for Tmux {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Tmux")
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

/// The tmux key name for "press Return" in a pane application's composer.
///
/// This is `Enter`, not `C-m`. Boss's tmux server runs with
/// `extended-keys on`, so once an application requests xterm
/// modifyOtherKeys mode 2 (`CSI > 4 ; 2 m`), `send-keys C-m` reaches it as
/// the modified key `ESC [27;5;109~` rather than Return, while `send-keys
/// Enter` still arrives as `\r` in every mode measured (see
/// `tools/boss/docs/investigations/ghostty-agy-pane-viability.md`, "The
/// submit key"). Outside that mode the two are the same byte, so `Enter` is
/// never worse than `C-m`.
pub const SUBMIT_KEY: &str = "Enter";

impl Tmux {
    /// Resolves tmux once to a canonical absolute path, scoped to `socket_path`.
    pub fn resolve(socket_path: impl Into<PathBuf>) -> Result<Self> {
        let program = which::which("tmux").context("locating tmux on PATH")?;
        let program =
            std::fs::canonicalize(&program).with_context(|| format!("canonicalizing tmux path {program:?}"))?;
        Self::from_path_with_socket(program, socket_path)
    }

    /// Creates a production controller targeting one explicit private socket.
    pub fn from_path_with_socket(program: impl Into<PathBuf>, socket_path: impl Into<PathBuf>) -> Result<Self> {
        Self::with_runner_and_socket(program, Arc::new(RealCommandRunner::without_boss_env()), socket_path)
    }

    /// Creates a controller with an explicit socket, for production and
    /// command-construction tests that need to exercise `-S`.
    ///
    /// Refuses in a test process when `socket_path` has production's *shape*
    /// (parent ends `Library/Application Support/Boss`, filename `tmux.sock`)
    /// — computed structurally via [`boss_log_files::is_production_shaped`],
    /// not by comparing `$HOME` (see that function's doc for why: it also
    /// catches a path inherited from a production engine running under a
    /// *different* `$HOME`, or with `HOME` unset here entirely). Unconditional
    /// on the runner, unlike [`Self::for_legacy_label_server_with_runner`]:
    /// no legitimate test ever needs to name this literal path, so there is
    /// no fake-runner-based coverage to preserve by narrowing the check.
    pub fn with_runner_and_socket(
        program: impl Into<PathBuf>,
        runner: Arc<dyn CommandRunner>,
        socket_path: impl Into<PathBuf>,
    ) -> Result<Self> {
        let socket_path = socket_path.into();
        if !socket_path.is_absolute() {
            bail!("tmux socket path must be absolute: {socket_path:?}");
        }
        if boss_log_files::is_test_process()
            && boss_log_files::is_production_shaped(&socket_path, boss_log_files::TMUX_SOCKET_FILENAME)
        {
            bail!(
                "refusing to address the production tmux socket ({}) from a test process — a test must \
                 use a private socket path (e.g. TEST_SOCKET_PATH), never production's",
                socket_path.display()
            );
        }
        Self::with_runner_for_server(program, runner, ServerAddress::Socket(socket_path))
    }

    /// Controller for the pre-move `tmux -L boss` server. Used only by the
    /// boot-time drain that adopts or surfaces sessions that survived the
    /// socket relocation. New sessions must not be created on this handle.
    pub fn for_legacy_label_server(program: impl Into<PathBuf>) -> Result<Self> {
        Self::for_legacy_label_server_with_runner(program, Arc::new(RealCommandRunner::without_boss_env()))
    }

    /// Test/drain variant of [`Self::for_legacy_label_server`] with an
    /// injectable process runner.
    ///
    /// `-L boss` addresses tmux's default socket directory — unlike
    /// [`Self::with_runner_and_socket`] there is no path parameter to check
    /// the shape of, so a test process cannot be isolated from it by
    /// construction. Refuses whenever `runner.is_real()` — the runner that
    /// could actually reach the live server — leaving every existing test
    /// that injects a fake/stub/scripted runner to exercise legacy-vs-socket
    /// server *selection* logic exactly as before: a fake runner can never
    /// reach a real server no matter what it is pointed at.
    pub fn for_legacy_label_server_with_runner(
        program: impl Into<PathBuf>,
        runner: Arc<dyn CommandRunner>,
    ) -> Result<Self> {
        if boss_log_files::is_test_process() && runner.is_real() {
            bail!(
                "refusing to construct a legacy `-L boss` tmux handle with the real command runner from a \
                 test process — `-L boss` addresses tmux's shared default socket directory and cannot be \
                 scoped to a private path; inject a fake CommandRunner instead"
            );
        }
        Self::with_runner_for_server(program, runner, ServerAddress::Label)
    }

    fn with_runner_for_server(
        program: impl Into<PathBuf>,
        runner: Arc<dyn CommandRunner>,
        server: ServerAddress,
    ) -> Result<Self> {
        let program = program.into();
        if !program.is_absolute() {
            bail!("tmux executable path must be absolute: {program:?}");
        }
        Ok(Self {
            blocking_dialog_markers: Vec::new(),
            program,
            runner,
            server,
            version: tokio::sync::OnceCell::new(),
        })
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Process runner this handle uses. Callers that need a second handle
    /// against a different server (the pre-move `-L boss` server) pass this
    /// to [`Self::for_legacy_label_server_with_runner`] so a stubbed socket
    /// handle stays stubbed instead of swapping in [`RealCommandRunner`].
    pub fn runner(&self) -> Arc<dyn CommandRunner> {
        Arc::clone(&self.runner)
    }

    /// Socket this handle addresses. `None` for a legacy `-L boss` handle.
    pub fn socket_path(&self) -> Option<&Path> {
        match &self.server {
            ServerAddress::Socket(path) => Some(path),
            ServerAddress::Label => None,
        }
    }

    /// Durable server identity recorded on `work_runs.tmux_server_label`:
    /// the absolute socket path, or the literal [`SERVER_LABEL`] for a
    /// session that still lives on the pre-move `-L boss` server.
    pub fn server_identity(&self) -> String {
        match &self.server {
            ServerAddress::Socket(path) => path.display().to_string(),
            ServerAddress::Label => SERVER_LABEL.to_owned(),
        }
    }

    /// Operator-facing command prefix (`tmux -S <socket>` or `tmux -L boss`).
    ///
    /// The addressing flags come from the same server argv spawn uses,
    /// with the value POSIX-quoted for paste.
    pub fn operator_prefix(&self) -> String {
        match &self.server {
            ServerAddress::Label => format!("tmux {}", self.server_shell_args()),
            ServerAddress::Socket(path) => operator_prefix_for_socket(path),
        }
    }

    /// If this handle targets a socket file that exists but no server is
    /// listening, unlink it so later commands can start a fresh server.
    /// No-op for a label-addressed handle, a missing file, or a live server.
    pub fn unlink_stale_socket_file(&self) -> Result<bool> {
        let Some(path) = self.socket_path() else {
            return Ok(false);
        };
        unlink_stale_unix_socket(path)
    }

    /// Operator-facing attach command for an already-verified session.
    ///
    /// Uses this handle's resolved executable and the same server
    /// addressing spawn uses. No `exec` prefix:
    /// this is meant to be pasted into an existing shell, so detaching
    /// from the session should return to a prompt. The program, socket
    /// (or label), and session name are POSIX-quoted so a path with
    /// spaces (`Application Support`) pastes as one token.
    pub fn attach_session_command(&self, session_name: &str) -> String {
        format!(
            "{} {} attach-session -t {}",
            quote_for_shell(&self.program.display().to_string()),
            self.server_shell_args(),
            quote_for_shell(session_name),
        )
    }

    /// Probes the resolved executable's version before the engine accepts work.
    ///
    /// Memoized: the version of a resolved executable cannot change while
    /// this handle is in use, so only the first call forks `tmux -V`.
    pub async fn version(&self) -> Result<TmuxVersion> {
        self.version
            .get_or_try_init(|| async {
                let mut args = self.server_args();
                args.push("-V".into());
                let output = self.invoke(args).await?;
                TmuxVersion::parse(&output.stdout)
            })
            .await
            .copied()
    }

    /// Fresh executable version; unlike compatibility probes this detects upgrades.
    pub async fn version_output(&self) -> Result<String> {
        let mut args = self.server_args();
        args.push("-V".into());
        Ok(self.invoke(args).await?.stdout.trim().to_owned())
    }

    /// The running server may predate an executable upgrade. Never starts a server.
    pub async fn server_version_output(&self) -> Result<Option<String>> {
        let mut args = self.server_args();
        args.extend(["display-message".into(), "-p".into(), "#{version}".into()]);
        let output = self.run(&args).await?;
        if output.success {
            Ok(Some(format!("tmux {}", output.stdout.trim())))
        } else if is_absent_server_stderr(&output.stderr) {
            Ok(None)
        } else {
            command_failed(&args, &output)
        }
    }

    /// Starts the private server and applies settings before any window exists.
    ///
    /// tmux shuts down an empty server by default. Sending `start-server` and
    /// the initial settings in one command sequence lets the caller set
    /// `exit-empty=off` before the client disconnects, while global defaults
    /// such as `history-limit` still take effect for the first window.
    /// Session-scoped settings are rejected because there is no session yet.
    pub async fn start_server_with_options(&self, settings: &[OptionSetting<'_>]) -> Result<()> {
        let mut args = self.server_args();
        args.push("start-server".into());
        push_option_commands(&mut args, settings, true)?;
        self.invoke(args).await.map(|_| ())
    }

    /// Starts the private server with the defaults every Boss worker window
    /// needs, in one command sequence so they land before the first window.
    ///
    /// `exit-empty=off` keeps the still-windowless server alive;
    /// `history-limit` only affects windows created afterwards, so it must be
    /// set here; `remain-on-exit` lets a dead pane's exit status be observed.
    /// Driver transcripts, not tmux history, are the durable record, so the
    /// history is bounded at [`PRIVATE_SERVER_HISTORY_LIMIT`]. Also clears any
    /// per-launch `BOSS_*` variables from the server's global environment so
    /// surviving servers do not hand stale values to later sessions.
    pub async fn start_private_server(&self) -> Result<()> {
        let mut args = self.server_args();
        args.push("start-server".into());
        push_option_commands(
            &mut args,
            &[
                OptionSetting {
                    scope: OptionScope::Server,
                    option: "exit-empty",
                    value: "off",
                },
                OptionSetting {
                    scope: OptionScope::Global,
                    option: "history-limit",
                    value: PRIVATE_SERVER_HISTORY_LIMIT,
                },
                OptionSetting {
                    scope: OptionScope::Global,
                    option: "remain-on-exit",
                    value: "on",
                },
            ],
            true,
        )?;
        for name in PER_LAUNCH_GLOBAL_ENV_UNSETS {
            args.extend([";".into(), "set-environment".into(), "-gu".into(), name.into()]);
        }
        self.invoke(args).await.map(|_| ())
    }

    /// Creates a detached, single-command session with environment set atomically.
    pub async fn new_session(&self, session: &NewSession) -> Result<()> {
        self.new_session_with_exec_wrapper(session, false).await
    }

    /// Creates a detached, single-command session, optionally replacing the
    /// outer tmux shell with `exec python3 ...` when host process management
    /// wraps the command so `pane_pid` resolves to the launched process.
    pub async fn new_session_with_exec_wrapper(&self, session: &NewSession, exec_host_wrapper: bool) -> Result<()> {
        session.validate()?;
        let mut args = self.server_args();
        args.extend([
            "new-session".into(),
            "-d".into(),
            "-s".into(),
            session.name.clone().into(),
        ]);
        for (name, value) in &session.environment {
            args.extend(["-e".into(), format!("{name}={value}").into()]);
        }
        let command = if self.runner.manages_host_processes() {
            let single_registration = session
                .environment
                .get(boss_worker_processes::SINGLE_REGISTRATION_ENV)
                .map(|value| value != "0")
                .unwrap_or(true);
            let script = quote_for_shell(&boss_worker_processes::install_with_options(single_registration).await?);
            let prefix = if exec_host_wrapper { "exec " } else { "" };
            format!(
                "{prefix}python3 {script} --exec-file {}",
                quote_for_shell(&session.command)
            )
        } else {
            session.command.clone()
        };
        args.extend([
            "-c".into(),
            session.working_directory.clone().into_os_string(),
            command.into(),
        ]);
        self.invoke(args).await.map(|_| ())
    }

    /// Lists sessions and their inexpensive token mirrors in one server call.
    pub async fn list_sessions(&self) -> Result<Vec<Session>> {
        let mut args = self.server_args();
        args.extend([
            "list-sessions".into(),
            "-F".into(),
            "#{session_name}\t#{@boss_spawn_token}".into(),
        ]);
        let output = self.run(&args).await?;
        if !output.success {
            if is_absent_server_stderr(&output.stderr) || output.stderr.trim_end() == "no sessions" {
                return Ok(Vec::new());
            }
            return command_failed(&args, &output);
        }
        output
            .stdout
            .lines()
            .filter(|line| !line.is_empty())
            .map(parse_session)
            .collect()
    }

    /// Reads a session environment variable. An unset variable is `None`.
    pub async fn show_environment(&self, session: &str, name: &str) -> Result<Option<String>> {
        validate_value("session name", session)?;
        validate_value("environment name", name)?;
        let mut args = self.server_args();
        args.extend(["show-environment".into(), "-t".into(), session.into(), name.into()]);
        let output = self.run(&args).await?;
        if output.success {
            let value = output.stdout.trim_end();
            let prefix = format!("{name}=");
            return value
                .strip_prefix(&prefix)
                .map(|value| Some(value.to_owned()))
                .ok_or_else(|| anyhow::anyhow!("unexpected tmux environment output for {name:?}: {value:?}"));
        }
        if is_diagnostic(&output.stderr, &["unknown variable", "environment variable not found"])
            || is_absent_session_stderr(&output.stderr)
        {
            return Ok(None);
        }
        command_failed(&args, &output)
    }

    /// Sets or unsets (`value: None`) a session-scoped environment variable.
    pub async fn set_environment(&self, session: &str, name: &str, value: Option<&str>) -> Result<()> {
        validate_value("session name", session)?;
        validate_value("environment name", name)?;
        let mut args = self.server_args();
        args.extend(["set-environment".into(), "-t".into(), session.into()]);
        match value {
            Some(value) => {
                validate_value("environment value", value)?;
                args.extend([name.into(), value.into()]);
            }
            None => {
                args.extend(["-u".into(), name.into()]);
            }
        }
        self.invoke(args).await.map(|_| ())
    }

    /// Sources tmux commands from `content` into `session`'s scope, as
    /// `source-file -t <session> -` with `content` piped over stdin (`-`
    /// reads the file from stdin — no temp file needed, mirroring how
    /// [`Self::send_keys`] streams multi-line text through `load-buffer`).
    ///
    /// A `set` command in `content` that omits `-g` resolves against the
    /// `-t` target, so this applies session-scoped options to `session`
    /// alone rather than the whole server. A `set -g` in `content` still
    /// means "every session on the server", regardless of `-t` — callers
    /// that need session scoping must omit `-g` in the sourced content.
    pub async fn source_file(&self, session: &str, content: &str) -> Result<()> {
        validate_value("session name", session)?;
        let mut args = self.server_args();
        args.extend(["source-file".into(), "-t".into(), session.into(), "-".into()]);
        self.invoke_with_stdin(args, content.as_bytes()).await.map(|_| ())
    }

    /// Sets a per-session tmux option such as `@boss_spawn_token`.
    pub async fn set_option(&self, session: &str, option: &str, value: &str) -> Result<()> {
        validate_value("session name", session)?;
        validate_value("option name", option)?;
        validate_value("option value", value)?;
        let mut args = self.server_args();
        args.extend([
            "set-option".into(),
            "-t".into(),
            session.into(),
            option.into(),
            value.into(),
        ]);
        self.invoke(args).await.map(|_| ())
    }

    /// Applies several option assignments in one tmux command sequence.
    ///
    /// The individual `set-option` commands retain tmux's normal scopes, but
    /// using its `\;` separator avoids a process launch for every assignment.
    pub async fn set_options(&self, settings: &[OptionSetting<'_>]) -> Result<()> {
        if settings.is_empty() {
            return Ok(());
        }
        let mut args = self.server_args();
        push_option_commands(&mut args, settings, false)?;
        self.invoke(args).await.map(|_| ())
    }

    /// Reads one per-session tmux option, returning `None` when it is unset.
    pub async fn show_option(&self, session: &str, option: &str) -> Result<Option<String>> {
        validate_value("session name", session)?;
        validate_value("option name", option)?;
        let mut args = self.server_args();
        args.extend([
            "show-options".into(),
            "-v".into(),
            "-t".into(),
            session.into(),
            option.into(),
        ]);
        let output = self.run(&args).await?;
        if output.success {
            return Ok(Some(output.stdout.trim_end().to_owned()));
        }
        if is_diagnostic(&output.stderr, &["invalid option", "unknown option"]) {
            return Ok(None);
        }
        command_failed(&args, &output)
    }

    /// Sets a server-scoped tmux option, such as `@boss_engine_owner`.
    /// Server options are not addressed to any session — there is no `-t`.
    pub async fn set_server_option(&self, option: &str, value: &str) -> Result<()> {
        validate_value("option name", option)?;
        validate_value("option value", value)?;
        let mut args = self.server_args();
        args.extend(["set-option".into(), "-s".into(), option.into(), value.into()]);
        self.invoke(args).await.map(|_| ())
    }

    /// Reads one server-scoped tmux option, returning `None` when it is unset.
    pub async fn show_server_option(&self, option: &str) -> Result<Option<String>> {
        validate_value("option name", option)?;
        let mut args = self.server_args();
        args.extend(["show-options".into(), "-s".into(), "-v".into(), option.into()]);
        let output = self.run(&args).await?;
        if output.success {
            return Ok(Some(output.stdout.trim_end().to_owned()));
        }
        if is_diagnostic(&output.stderr, &["invalid option", "unknown option"]) {
            return Ok(None);
        }
        command_failed(&args, &output)
    }

    /// Submits text as the app transport does: trailing line endings are
    /// removed, multi-line text is bracketed-pasted, and exactly one Return
    /// follows. Single-line text keeps the bounded literal-key chunking.
    pub async fn send_keys(&self, session: &str, text: &str) -> Result<()> {
        self.send_keys_with_submit_settle(session, text, std::time::Duration::ZERO)
            .await
    }

    /// [`Self::send_keys`], waiting `submit_settle` between the last byte of
    /// text and the Return that submits it.
    ///
    /// For an application that infers a paste from how fast keys arrive and
    /// then reads a Return landing right behind the text as part of that
    /// paste, a newline in the composer, rather than as the submit. The wait
    /// is what lets such an application close its paste window first. Zero is
    /// exactly [`Self::send_keys`].
    pub async fn send_keys_with_submit_settle(
        &self,
        session: &str,
        text: &str,
        submit_settle: std::time::Duration,
    ) -> Result<()> {
        validate_value("session name", session).map_err(tag_pre_write_failure)?;
        if text.contains('\0') {
            return Err(tag_pre_write_failure(anyhow::anyhow!(
                "tmux key input cannot contain NUL"
            )));
        }
        let text = text.trim_end_matches(['\r', '\n']);
        let wrote_any = if text.contains(['\r', '\n']) {
            self.check_blocking_dialog(session)
                .await
                .map_err(tag_pre_write_failure)?;
            let buffer_name = format!(
                "boss-deliver-{session}-{}",
                PASTE_BUFFER_SEQ.fetch_add(1, Ordering::Relaxed)
            );
            validate_value("buffer name", &buffer_name).map_err(tag_pre_write_failure)?;
            let mut args = self.server_args();
            args.extend([
                "load-buffer".into(),
                "-b".into(),
                buffer_name.clone().into(),
                "-".into(),
            ]);
            self.invoke_with_stdin(args, text.as_bytes())
                .await
                .map_err(tag_pre_write_failure)?;
            let mut args = self.server_args();
            args.extend([
                "paste-buffer".into(),
                "-b".into(),
                buffer_name.clone().into(),
                "-p".into(),
                "-d".into(),
                "-t".into(),
                session.into(),
            ]);
            if let Err(error) = self.check_blocking_dialog(session).await {
                let mut cleanup = self.server_args();
                cleanup.extend(["delete-buffer".into(), "-b".into(), buffer_name.into()]);
                let _ = self.invoke(cleanup).await;
                return Err(tag_pre_write_failure(error));
            }
            self.invoke(args).await?;
            true
        } else {
            self.send_literal_chunks(session, text).await?
        };
        if !submit_settle.is_zero() {
            sleep(submit_settle).await;
        }
        self.send_key_excluding(session, SUBMIT_KEY, text, !wrote_any).await
    }

    /// Takes `session`'s pane out of any tmux mode, so the keys sent next
    /// reach the pane's application. Returns whether the pane was in one.
    ///
    /// While a pane is in a mode (copy-mode, entered by scrolling, which a
    /// session with `mouse on` does on the first wheel tick), `send-keys`
    /// hands every key to that mode's key table instead of the application:
    /// literal text is run as copy-mode commands, `Enter` is swallowed, so a
    /// bracketed paste lands in the composer and is never submitted, and
    /// `Escape` only leaves the mode. Each of those returns success. Call
    /// this before any key the application must receive.
    ///
    /// `copy-mode -q` leaves every mode and is a successful no-op outside
    /// one, so a pane that leaves its mode between the read and the command
    /// is not an error.
    pub async fn leave_pane_modes(&self, session: &str) -> Result<bool> {
        if self.display_message(session, DisplayField::PaneInMode).await? != "1" {
            return Ok(false);
        }
        let mut args = self.server_args();
        args.extend(["copy-mode".into(), "-q".into(), "-t".into(), session.into()]);
        self.invoke(args).await?;
        Ok(true)
    }

    async fn send_literal_chunks(&self, session: &str, text: &str) -> Result<bool> {
        let mut wrote_any = false;
        for chunk in utf8_chunks(text, DEFAULT_SEND_CHUNK_BYTES) {
            let chunk = if chunk == ";" { "\\;" } else { chunk };
            let mut args = self.server_args();
            args.extend([
                "send-keys".into(),
                "-t".into(),
                session.into(),
                "-l".into(),
                "--".into(),
                chunk.into(),
            ]);
            let check = self.check_blocking_dialog(session).await;
            if let Err(error) = check {
                return Err(if wrote_any { error } else { tag_pre_write_failure(error) });
            }
            self.invoke(args).await?;
            wrote_any = true;
            sleep(DEFAULT_SEND_CHUNK_DELAY).await;
        }
        Ok(wrote_any)
    }

    /// Sends one named tmux key without submitting text. This is for control
    /// input such as `Escape`; callers that need a text prompt should use
    /// [`Self::send_keys`], which deliberately follows the literal text with
    /// a separate Return keypress.
    pub async fn send_key(&self, session: &str, key: &str) -> Result<()> {
        self.send_key_excluding(session, key, "", true).await
    }

    async fn send_key_excluding(&self, session: &str, key: &str, payload: &str, pre_write: bool) -> Result<()> {
        let map_pre_write = |err| if pre_write { tag_pre_write_failure(err) } else { err };
        validate_value("session name", session).map_err(map_pre_write)?;
        validate_value("tmux key", key).map_err(map_pre_write)?;
        let mut args = self.server_args();
        args.extend(["send-keys".into(), "-t".into(), session.into(), key.into()]);
        self.check_blocking_dialog_excluding(session, payload)
            .await
            .map_err(map_pre_write)?;
        self.invoke(args).await.map(|_| ())
    }

    /// Presses the key that submits a pane application's composer.
    ///
    /// Sends [`SUBMIT_KEY`], never `C-m`: see that constant for why. Every
    /// engine path that ends a delivery with Return goes through here.
    pub async fn send_submit(&self, session: &str) -> Result<()> {
        self.send_key(session, SUBMIT_KEY).await
    }

    /// [`Self::send_submit`], gated on `permitted` evaluated after the blocking
    /// dialog capture and immediately before the key is sent. The capture is
    /// an await point; state that justified the Return can change during it.
    /// `Ok(false)` means nothing was sent because `permitted` declined.
    pub async fn send_submit_if(&self, session: &str, permitted: impl FnOnce() -> bool) -> Result<bool> {
        self.send_key_if(session, SUBMIT_KEY, permitted).await
    }

    /// Send a named key only if permitted after the asynchronous dialog guard.
    pub async fn send_key_if(&self, session: &str, key: &str, permitted: impl FnOnce() -> bool) -> Result<bool> {
        validate_value("session name", session)?;
        validate_value("tmux key", key)?;
        let mut args = self.server_args();
        args.extend(["send-keys".into(), "-t".into(), session.into(), key.into()]);
        self.check_blocking_dialog_excluding(session, "").await?;
        if !permitted() {
            return Ok(false);
        }
        self.invoke(args).await.map(|_| true)
    }

    /// Captures the visible text of a detached session's pane.
    pub async fn capture_pane(&self, session: &str) -> Result<String> {
        validate_value("session name", session)?;
        let mut args = self.server_args();
        args.extend(["capture-pane".into(), "-p".into(), "-t".into(), session.into()]);
        Ok(self.invoke(args).await?.stdout)
    }

    /// Capture recent history as well as the screen, so startup chrome is
    /// retained after a long prompt or early tool output scrolls it away.
    pub async fn capture_pane_with_history(&self, session: &str) -> Result<String> {
        validate_value("session name", session)?;
        let mut args = self.server_args();
        args.extend([
            "capture-pane".into(),
            "-p".into(),
            "-S".into(),
            "-2000".into(),
            "-t".into(),
            session.into(),
        ]);
        Ok(self.invoke(args).await?.stdout)
    }

    /// Destroys `session` only after confirming its live `BOSS_SPAWN_TOKEN`
    /// matches `expected_token` exactly — the sole sanctioned way to kill a
    /// Boss-owned tmux session. This crate deliberately exposes no "kill by
    /// name alone" entry point: a caller that has not durably recorded the
    /// token it expects cannot destroy anything through this API.
    ///
    /// `Ok(Absent)` means the session was already gone (or never carried a
    /// Boss token), which is treated as an idempotent success rather than
    /// an error so repeated teardown calls stay safe.
    /// `Err(KillSessionError::TokenMismatch)` means a session answers to
    /// `session`, but with a *different* token: refuses to touch it, since
    /// destroying it would tear down a worker this caller does not own —
    /// this is the guard against a session name recycled onto a different
    /// execution after the original session was destroyed.
    pub async fn kill_session_verified(
        &self,
        session: &str,
        expected_token: &str,
    ) -> std::result::Result<KillSessionOutcome, KillSessionError> {
        validate_value("session name", session)?;
        validate_value("expected token", expected_token)?;
        match self.show_environment(session, BOSS_SPAWN_TOKEN_ENV).await? {
            None => {
                self.cleanup_worker_processes(expected_token).await?;
                Ok(KillSessionOutcome::Absent)
            }
            Some(actual) if actual == expected_token => {
                if self.runner.manages_host_processes() {
                    boss_worker_processes::capture(BOSS_SPAWN_TOKEN_ENV, expected_token).await?;
                }
                // The session can still die on its own between the token
                // read above and this call — the ordinary worker-completion
                // race. Treat a kill that fails because the session is
                // already gone as Absent, not a hard error, so this window
                // doesn't leak the identity columns the way an unclassified
                // Refused would.
                let killed = self.kill_session_unchecked(session).await?;
                self.cleanup_worker_processes(expected_token).await?;
                if killed {
                    Ok(KillSessionOutcome::Killed)
                } else {
                    Ok(KillSessionOutcome::Absent)
                }
            }
            Some(actual) => Err(KillSessionError::TokenMismatch {
                session: session.to_owned(),
                expected: expected_token.to_owned(),
                actual,
            }),
        }
    }

    /// Detached shells retain the spawn token even after setsid and reparenting.
    /// Await their exit before callers preserve files or return the lease.
    pub async fn cleanup_worker_processes(&self, token: &str) -> Result<()> {
        if self.runner.manages_host_processes() {
            boss_worker_processes::cleanup(BOSS_SPAWN_TOKEN_ENV, token, "").await?;
        }
        Ok(())
    }

    /// Some drivers strip token-like variables from their tool shells (Codex
    /// removes `*TOKEN*`), so a reparented background shell carries only the
    /// run id. Stop everything that still carries this run's id.
    pub async fn cleanup_run_processes(&self, run_id: &str, workspace: &Path) -> Result<()> {
        if self.runner.manages_host_processes() {
            boss_worker_processes::cleanup("BOSS_RUN_ID", run_id, &workspace.to_string_lossy()).await?;
        }
        Ok(())
    }

    /// A stopped remote worker must also prove that no unrelated process still
    /// occupies its lease before the hub can preserve and release it.
    pub async fn verify_workspace_quiescent(&self, workspace: &Path) -> Result<()> {
        if self.runner.manages_host_processes() {
            let result = boss_worker_processes::cleanup("BOSS_RUN_ID", "", &workspace.to_string_lossy()).await?;
            // Unowned-only occupants are worded as the hub's
            // `UnownedOccupants` report so it can apply its bounded release
            // across the stop result; any owned or unreadable occupant keeps
            // the plain message and the lease.
            anyhow::ensure!(
                !result.stray_only(),
                "unowned workspace occupants {:?}",
                result.occupants
            );
            anyhow::ensure!(
                result.empty(),
                "workspace occupants {:?} (owners {:?}); unreadable processes {:?}",
                result.occupants,
                result.owners,
                result.unknown
            );
        }
        Ok(())
    }

    /// Private teardown primitive; `kill_session_verified` is the public entry point.
    /// Detaches viewers and kills only behind an in-queue empty-attached-list guard.
    /// Returns `Ok(true)` when killed, `Ok(false)` when absent, or `Err` on failure.
    /// If viewers remain after the polling budget, returns `Err` with the session alive.
    async fn kill_session_unchecked(&self, session: &str) -> Result<bool> {
        let target = format!("={session}");
        let mut detach = self.server_args();
        detach.extend(["detach-client".into(), "-s".into(), target.clone().into()]);

        // detach-client requests an asynchronous handshake. Check inside tmux's
        // command queue immediately before kill-session, so a new attachment
        // between our subprocesses cannot leave a sessionless tty reader behind.
        // session_attached excludes CLIENT_EXIT before the handshake finishes;
        // session_attached_list includes every client whose session is still set.
        let mut kill = self.server_args();
        kill.extend([
            "if-shell".into(),
            "-F".into(),
            "-t".into(),
            // if-shell takes a pane target: the colon makes this an exact
            // session, rather than an ambiguous pane/window name.
            format!("{target}:").into(),
            "#{==:#{session_attached_list},}".into(),
            format!("kill-session -t {}", quote_for_shell(&target)).into(),
            "display-message -p boss-viewers-attached".into(),
        ]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let output = self.run(&detach).await?;
            if !output.success {
                if is_absent_session_stderr(&output.stderr) {
                    return Ok(false);
                }
                // tmux still resolves an implicit target client for detach-client
                // even with -s. With no viewers it reports this diagnostic. The
                // guarded kill below independently verifies that the list is empty.
                if !is_diagnostic(&output.stderr, &["no current client"]) {
                    return command_failed(&detach, &output);
                }
            }
            let output = self.run(&kill).await?;
            if !output.success {
                if is_absent_session_stderr(&output.stderr) {
                    return Ok(false);
                }
                return command_failed(&kill, &output);
            }
            if output.stdout.trim() != "boss-viewers-attached" {
                return Ok(true);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("refusing kill-session for {session:?}: viewers have not finished detaching");
            }
            sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Destroys the entire private tmux server, tearing down every session
    /// on it. This is for test teardown of a server a fixture started
    /// itself (e.g. via [`Self::start_server_with_options`]); production
    /// code destroys only its own session, through
    /// [`Self::kill_session_verified`], and never the shared server.
    ///
    /// A server that is already gone is treated as success, so repeated
    /// teardown calls stay idempotent.
    pub async fn kill_server(&self) -> Result<()> {
        let mut args = self.server_args();
        args.push("kill-server".into());
        let output = self.run(&args).await?;
        if output.success || is_absent_server_stderr(&output.stderr) {
            return Ok(());
        }
        command_failed(&args, &output)
    }

    /// Reads one known pane/window field without parsing a pane capture.
    pub async fn display_message(&self, session: &str, field: DisplayField) -> Result<String> {
        validate_value("session name", session)?;
        let mut args = self.server_args();
        args.extend([
            "display-message".into(),
            "-p".into(),
            "-t".into(),
            session.into(),
            field.format().into(),
        ]);
        Ok(self.invoke(args).await?.stdout.trim_end().to_owned())
    }

    fn server_args(&self) -> Vec<OsString> {
        let (flag, value) = self.server_arg_pair();
        vec![flag.into(), value]
    }

    /// Spawn's server argv, formatted for a human to paste into a shell.
    ///
    /// One source of truth: the flag and value are `server_arg_pair`;
    /// only the value is quoted.
    fn server_shell_args(&self) -> String {
        let (flag, value) = self.server_arg_pair();
        format!("{flag} {}", quote_for_shell(&value.to_string_lossy()))
    }

    fn server_arg_pair(&self) -> (&'static str, OsString) {
        match &self.server {
            ServerAddress::Label => ("-L", SERVER_LABEL.into()),
            ServerAddress::Socket(path) => ("-S", path.clone().into_os_string()),
        }
    }

    async fn invoke(&self, args: Vec<OsString>) -> Result<CommandOutput> {
        let output = self.run(&args).await?;
        if output.success {
            Ok(output)
        } else {
            command_failed(&args, &output)
        }
    }

    async fn invoke_with_stdin(&self, args: Vec<OsString>, stdin: &[u8]) -> Result<CommandOutput> {
        let output = self
            .runner
            .run_with_stdin(&self.program, &args, None, stdin)
            .await
            .with_context(|| format!("spawning tmux executable {:?}", self.program))?;
        if output.success {
            Ok(output)
        } else {
            command_failed(&args, &output)
        }
    }

    async fn run(&self, args: &[OsString]) -> Result<CommandOutput> {
        self.runner
            .run(&self.program, args, None)
            .await
            .with_context(|| format!("spawning tmux executable {:?}", self.program))
    }
}

/// Appends `set-option` commands for `settings` onto an in-progress argv,
/// shared by [`Tmux::start_server_with_options`] and [`Tmux::set_options`].
///
/// `leading_separator` selects the two entry points' differing separator
/// placement: `start_server_with_options` follows a leading `start-server`
/// and needs a `;` before every setting, while `set_options` needs one only
/// between settings. `leading_separator` also marks the "starting an empty
/// server" context, where a session-scoped option is rejected outright —
/// there is no session yet for `-t` to address.
fn push_option_commands(
    args: &mut Vec<OsString>,
    settings: &[OptionSetting<'_>],
    leading_separator: bool,
) -> Result<()> {
    for (index, setting) in settings.iter().enumerate() {
        validate_value("option name", setting.option)?;
        validate_value("option value", setting.value)?;
        if leading_separator || index != 0 {
            args.push(";".into());
        }
        args.push("set-option".into());
        match setting.scope {
            OptionScope::Server => args.push("-s".into()),
            OptionScope::Session(session) => {
                if leading_separator {
                    bail!("cannot set a session option while starting an empty tmux server");
                }
                validate_value("session name", session)?;
                args.extend(["-t".into(), session.into()]);
            }
            OptionScope::Global => args.push("-g".into()),
        }
        args.extend([setting.option.into(), setting.value.into()]);
    }
    Ok(())
}

fn parse_session(line: &str) -> Result<Session> {
    let (name, token) = line
        .split_once('\t')
        .ok_or_else(|| unparseable_session_row_error(line))?;
    validate_value("session name", name)?;
    Ok(Session {
        name: name.to_owned(),
        spawn_token: (!token.is_empty()).then(|| token.to_owned()),
    })
}

/// Diagnose a `list-sessions` row that carries no TAB delimiter.
///
/// The overwhelmingly likely cause is that the calling process had no UTF-8
/// locale: tmux's `server_client_print()` runs output through
/// `utf8_sanitize()` for any client it does not consider UTF-8 capable, and
/// that rewrites every non-printable byte — the TAB delimiter included — to
/// `_`. Naming that here turns an otherwise baffling parse failure into a
/// self-diagnosing one, because the sanitized row is indistinguishable from a
/// session whose name simply contains an underscore.
///
/// `boss_command_runner::RealCommandRunner` forces `LC_CTYPE=UTF-8` precisely
/// so this cannot happen in production; seeing it means some other spawner
/// reached tmux without a locale.
fn unparseable_session_row_error(line: &str) -> anyhow::Error {
    if line.contains('_') && !line.contains('\t') {
        return anyhow::anyhow!(
            "unexpected tmux list-sessions row: {line:?} — the TAB delimiter is missing and the row \
             contains '_', which is how tmux's utf8_sanitize() rewrites non-printable bytes for a \
             client with no UTF-8 locale. Check that LC_CTYPE/LC_ALL/LANG reach the tmux process."
        );
    }
    anyhow::anyhow!("unexpected tmux list-sessions row: {line:?}")
}

/// Unlink `path` when it exists as a unix socket with no listener. A live
/// server, a missing file, a non-socket file, or any other connect error is
/// left alone.
///
/// Linux `connect(2)` returns `ECONNREFUSED` for a regular file as well as
/// for a socket with no listener, so the file-type check is load-bearing:
/// matching on the connect error alone would delete non-socket files.
fn unlink_stale_unix_socket(path: &Path) -> Result<bool> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| format!("stat tmux socket {}", path.display()));
        }
    };
    if !metadata.file_type().is_socket() {
        return Ok(false);
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Ok(false),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            std::fs::remove_file(path).with_context(|| format!("unlinking stale tmux socket {}", path.display()))?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

fn command_failed<T>(args: &[OsString], output: &CommandOutput) -> Result<T> {
    bail!(
        "tmux command {:?} exited {:?}: {}",
        args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
        output.code,
        output.stderr.trim()
    )
}

fn utf8_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + max_bytes).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end > start && &text[end..] == ";" {
            end -= 1;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}

#[cfg(test)]
mod tests;
