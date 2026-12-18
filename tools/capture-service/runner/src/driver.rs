//! Window capture after a repository-owned driver reports that a state is ready.
//!
//! The runner launches the app, then runs the driver. The driver brings the app
//! to the wanted state, writes one JSON line to the job control pipe named by
//! `CAPTURE_CONTROL_PIPE`, and exits 0. Only then does the signed helper
//! capture one window of the tracked app process. A PNG appearing on disk is
//! never treated as readiness.
use std::ffi::CString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use capture_protocol::plan::WindowSelector;
use serde::{Deserialize, Serialize};

use crate::NativeHost;
use crate::build::validate_png;
use crate::command::{Running, Spec, ensure_admitted};
use crate::ownership::{Journal, Record, now_ms};

/// Signing identifier of the capture helper. It is part of the designated
/// requirement that macOS privacy grants attach to, so it must not change.
pub const HELPER_IDENTIFIER: &str = "com.brianduff.capture-helper";

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_HELPER_MS: u64 = 30_000;

/// The installed helper and the Developer ID team that must have signed it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowHelper {
    pub path: PathBuf,
    pub team_id: String,
    /// Always `/usr/bin/codesign` outside tests.
    pub codesign: PathBuf,
}

impl WindowHelper {
    /// The same requirement that `sign-boss-app.sh sign-tool` embeds.
    pub fn requirement(&self) -> Result<String> {
        ensure!(
            self.team_id.len() == 10
                && self
                    .team_id
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
            "team id must be a 10-character Apple team id"
        );
        Ok(format!(
            "identifier \"{HELPER_IDENTIFIER}\" and anchor apple generic \
             and certificate 1[field.1.2.840.113635.100.6.2.6] \
             and certificate leaf[field.1.2.840.113635.100.6.1.13] \
             and certificate leaf[subject.OU] = \"{}\"",
            self.team_id
        ))
    }
}

/// A named failure of window capture. `code` is stable; `detail` says what to
/// do about it.
#[derive(Debug)]
pub struct WindowFailure {
    pub code: String,
    pub detail: String,
}

impl fmt::Display for WindowFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for WindowFailure {}

fn failure(code: &str, detail: impl Into<String>) -> anyhow::Error {
    WindowFailure {
        code: code.into(),
        detail: detail.into(),
    }
    .into()
}

/// One window state to capture.
pub(crate) struct Shot<'a> {
    pub state: &'a str,
    pub driver: Spec,
    pub window: &'a WindowSelector,
    pub output: &'a Path,
}

/// The single line a driver writes to the control pipe.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    event: String,
    /// Names for the app's windows, needed only for identifier selectors.
    #[serde(default)]
    windows: Vec<DeclaredWindow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaredWindow {
    identifier: String,
    /// The CoreGraphics window number (`NSWindow.windowNumber`).
    window_id: u32,
}

/// The single JSON object the helper prints.
#[derive(Deserialize)]
struct Report {
    status: String,
    code: Option<String>,
    message: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

/// A FIFO only this job writes to. A regular file cannot stand in for it.
struct ControlPipe {
    file: File,
    buffer: Vec<u8>,
}

impl ControlPipe {
    fn create(path: &Path) -> Result<Self> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` is a valid NUL-terminated path for the whole call.
        let status = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        if status != 0 {
            return Err(std::io::Error::last_os_error()).context("create control pipe");
        }
        // Holding a write end as well keeps an idle pipe from reading as EOF.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            file,
            buffer: Vec::new(),
        })
    }

    /// The readiness message, once a whole line has arrived.
    fn read(&mut self) -> Result<Option<Ready>> {
        let mut chunk = [0; 4096];
        while self.buffer.len() <= MAX_MESSAGE_BYTES {
            match self.file.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        if self.buffer.len() > MAX_MESSAGE_BYTES {
            return Err(failure("driver_protocol", "readiness message is too large"));
        }
        let Some(end) = self.buffer.iter().position(|b| *b == b'\n') else {
            return Ok(None);
        };
        let ready: Ready = serde_json::from_slice(&self.buffer[..end])
            .map_err(|error| failure("driver_protocol", format!("invalid readiness message: {error}")))?;
        if ready.event != "ready" {
            return Err(failure(
                "driver_protocol",
                format!("unexpected event {:?}", ready.event),
            ));
        }
        Ok(Some(ready))
    }
}

/// How the helper is told which window to capture.
fn selector_args(window: &WindowSelector, ready: &Ready) -> Result<[String; 2]> {
    match window {
        WindowSelector::ExactTitle(title) => Ok(["--title".into(), title.clone()]),
        WindowSelector::Identifier(identifier) => {
            let matches: Vec<_> = ready.windows.iter().filter(|w| &w.identifier == identifier).collect();
            match matches.as_slice() {
                [only] => Ok(["--window-id".into(), only.window_id.to_string()]),
                [] => Err(failure(
                    "window_not_found",
                    format!("the driver declared no window with identifier {identifier:?}"),
                )),
                _ => Err(failure(
                    "window_ambiguous",
                    format!(
                        "the driver declared {} windows with identifier {identifier:?}",
                        matches.len()
                    ),
                )),
            }
        }
    }
}

fn ensure_app_running(app: &mut Running) -> Result<()> {
    match app.exited()? {
        None => Ok(()),
        Some(status) => Err(failure("app_exited", format!("the app exited early: {status}"))),
    }
}

impl NativeHost {
    /// Refuse to launch anything unless the installed helper still carries the
    /// identity its privacy grant was given to.
    pub(crate) fn verify_window_helper(&self, journal: &Journal, record: &mut Record) -> Result<()> {
        let helper = self.window_helper()?;
        if !helper.path.is_file() {
            return Err(failure(
                "capture_helper_unavailable",
                format!(
                    "no helper at {}; install the signed capture helper",
                    helper.path.display()
                ),
            ));
        }
        let requirement = format!("={}", helper.requirement()?);
        let path = helper.path.to_str().context("non-UTF8 helper path")?;
        let spec = Spec::new(
            &helper.codesign,
            &journal.root,
            &["--verify", "--strict", "-R", &requirement, path],
        );
        record.phase_deadline_ms = record.phase_deadline_ms.min(now_ms().saturating_add(MAX_HELPER_MS));
        let deadline = Self::deadline(record);
        let output = self.commands.output(journal, record, spec, deadline)?;
        if !output.status.success() {
            return Err(failure(
                "signature_mismatch",
                format!(
                    "{path} does not satisfy the designated requirement of {HELPER_IDENTIFIER} \
                     for team {}. Re-sign it with `tools/boss/installer/sign-boss-app.sh sign-tool \
                     <helper> {HELPER_IDENTIFIER}`, then confirm its Screen Recording grant. \
                     codesign: {}",
                    helper.team_id,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        Ok(())
    }

    fn window_helper(&self) -> Result<&WindowHelper> {
        self.window.as_ref().ok_or_else(|| {
            failure(
                "capture_helper_unavailable",
                "window capture needs --capture-helper and --capture-team-id",
            )
        })
    }

    /// Drive the running `app` to one state and capture the selected window.
    pub(crate) fn capture_window(
        &self,
        journal: &Journal,
        record: &mut Record,
        app: &mut Running,
        shot: Shot<'_>,
    ) -> Result<()> {
        let Shot {
            state,
            mut driver,
            window,
            output,
        } = shot;
        let pipe_path = record.runtime.join(format!("ready-{state}.fifo"));
        journal.before(record, "create control pipe")?;
        let mut pipe = ControlPipe::create(&pipe_path)?;
        driver
            .env
            .insert("CAPTURE_CONTROL_PIPE".into(), pipe_path.to_string_lossy().into_owned());
        driver.env.insert("CAPTURE_APP_PID".into(), app.id().to_string());
        driver.env.insert("CAPTURE_STATE".into(), state.into());
        ensure_app_running(app)?;
        let ready = self.await_driver(journal, record, app, driver, &mut pipe)?;
        let selector = selector_args(window, &ready)?;

        if output.try_exists()? {
            return Err(failure("driver_protocol", "the driver wrote the capture output itself"));
        }
        let remaining = Self::deadline(record).saturating_sub(now_ms());
        // Shorter than the state deadline, so the helper can name its own timeout.
        let timeout = remaining.saturating_sub(1_000).max(remaining / 2).min(MAX_HELPER_MS);
        if timeout == 0 {
            return Err(failure("capture_timeout", "the state deadline expired before capture"));
        }
        let mut spec = Spec::new(&self.window_helper()?.path, &record.runtime, &["capture"]);
        spec.args.extend(["--pid".into(), app.id().to_string()]);
        spec.args.extend(selector);
        spec.args.extend([
            "--output".into(),
            output.to_str().context("non-UTF8 output")?.into(),
            "--timeout-ms".into(),
            timeout.to_string(),
        ]);
        for (key, directory) in [("HOME", "home"), ("TMPDIR", "scratch")] {
            spec.env.insert(
                key.into(),
                record.runtime.join(directory).to_string_lossy().into_owned(),
            );
        }
        let deadline = Self::deadline(record);
        let result = self.commands.output(journal, record, spec, deadline)?;
        let report: Report = serde_json::from_slice(&result.stdout).map_err(|_| {
            failure(
                "helper_failed",
                format!("the helper exited {} without a report", result.status),
            )
        })?;
        if report.status != "ok" || !result.status.success() {
            return Err(failure(
                report.code.as_deref().unwrap_or("helper_failed"),
                report
                    .message
                    .unwrap_or_else(|| format!("the helper exited {}", result.status)),
            ));
        }
        // An app that died mid-capture did not show the wanted state.
        ensure_app_running(app)?;
        app.poll(journal, record)?;
        let size = validate_png(output).map_err(|error| failure("invalid_png", format!("{error:#}")))?;
        if (report.width, report.height) != (Some(size.0), Some(size.1)) {
            return Err(failure("invalid_png", "PNG dimensions differ from the helper report"));
        }
        Ok(())
    }

    /// Run the driver to completion, requiring both its readiness message and
    /// a successful exit within the state deadline.
    fn await_driver(
        &self,
        journal: &Journal,
        record: &mut Record,
        app: &mut Running,
        driver: Spec,
        pipe: &mut ControlPipe,
    ) -> Result<Ready> {
        let deadline = Self::deadline(record);
        ensure!(now_ms() < deadline, "job deadline expired before effect");
        let mut driver = self.commands.start(journal, record, driver)?;
        let mut ready = None;
        loop {
            let status = driver.poll(journal, record)?;
            // Read after the exit check so a final write is never missed.
            if ready.is_none() {
                ready = pipe.read()?;
            }
            if let Some(status) = status {
                if !status.success() {
                    return Err(failure("driver_failed", format!("the driver exited {status}")));
                }
                return ready
                    .ok_or_else(|| failure("driver_not_ready", "the driver exited without signalling readiness"));
            }
            ensure_app_running(app)?;
            ensure_admitted(journal, record)?;
            if now_ms() >= deadline {
                let waiting_for = if ready.is_some() {
                    "exit after signalling"
                } else {
                    "signal readiness"
                };
                return Err(failure(
                    "driver_timeout",
                    format!("the driver did not {waiting_for} before the state deadline"),
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}
