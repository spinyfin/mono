//! Out-of-band account usage through Kiro V3's interactive local `/usage`
//! panel in a private PTY. V3 headless `/usage` is a model prompt and must
//! never be used here; KAS's ACP `initialize` advertises no account-usage
//! extension method.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::AgentDriver;
use boss_engine_driver_quota::DriverQuotaProbe;
use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome};

use super::environment::{KiroProcessEnvironment, qualify_kiro_binary};
use super::home::{
    kiro_homes_root, provision_credential_bridge, resolve_host_kiro_auth_dir, validate_credential_bridge,
};

pub struct KiroQuotaProbe;

const PTY_PROBE_SCRIPT: &str = include_str!("quota_pty.py");
/// Bound the private terminal interaction. The probe's own deadline is
/// slightly shorter so it can report the last screen for auth classification.
const PTY_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

#[async_trait::async_trait]
impl DriverQuotaProbe for KiroQuotaProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_KIRO
    }

    fn timeout(&self) -> Option<Duration> {
        // A first V3 launch starts KAS and creates its session before the
        // composer is ready; the PTY probe itself is bounded separately.
        Some(Duration::from_secs(75))
    }

    async fn probe(&self) -> DriverQuotaOutcome {
        match tokio::task::spawn_blocking(usage).await {
            Ok(Ok(output)) => boss_engine_driver_quota::kiro::parse_usage(&output),
            Ok(Err(UsageFailure::Quota(kind))) => unavailable(kind),
            Ok(Err(UsageFailure::ModelTurn)) => DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::ProbeFailed,
                reason: "Kiro /usage started a model turn; credit probing disabled until quota-probe/model-turn-disabled is removed after verifying the CLI".into(),
            },
            Err(_) => unavailable(DriverQuotaFailureKind::ProbeFailed),
        }
    }
}

fn unavailable(kind: DriverQuotaFailureKind) -> DriverQuotaOutcome {
    let reason = match kind {
        DriverQuotaFailureKind::NotInstalled => "Kiro CLI is not installed or could not be resolved",
        DriverQuotaFailureKind::NotAuthenticated => "Kiro is not signed in; run kiro-cli login",
        _ => "Could not read Kiro credits with kiro-cli chat --v3 terminal /usage",
    };
    DriverQuotaOutcome::Unavailable {
        kind,
        reason: reason.into(),
    }
}

#[derive(Debug, PartialEq)]
enum UsageFailure {
    Quota(DriverQuotaFailureKind),
    ModelTurn,
}

impl From<DriverQuotaFailureKind> for UsageFailure {
    fn from(kind: DriverQuotaFailureKind) -> Self {
        Self::Quota(kind)
    }
}

fn usage() -> Result<String, UsageFailure> {
    let root = kiro_homes_root().join("quota-probe");
    crate::runtime_location::outside_checkout(&root).map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    private_dir(&root).map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    if root
        .join("model-turn-disabled")
        .try_exists()
        .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?
    {
        return Err(UsageFailure::ModelTurn);
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("probe.lock"))
        .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    lock.try_lock().map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    let scratch = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&root)
        .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    // Reuse only the CLI's downloaded embedding model, not sessions or settings.
    // Serializing users of this cache also prevents concurrent partial downloads.
    let models = root.join("semantic-models");
    private_dir(&models).map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    let binary = qualify_kiro_binary(scratch.path()).map_err(|error| {
        if error.downcast_ref::<super::environment::KiroNotInstalled>().is_some() {
            DriverQuotaFailureKind::NotInstalled
        } else {
            DriverQuotaFailureKind::ProbeFailed
        }
    })?;
    let auth = resolve_host_kiro_auth_dir();
    let command = prepare_command(
        scratch.path(),
        &models,
        auth.as_deref(),
        binary.executable_path.as_path(),
    )
    .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    validate_credential_bridge(&scratch.path().join("process-home"), auth.as_deref())
        .map_err(|_| DriverQuotaFailureKind::NotAuthenticated)?;
    guarded_usage(&root, command)
}

fn guarded_usage(root: &Path, command: Command) -> Result<String, UsageFailure> {
    let disabled = root.join("model-turn-disabled");
    if disabled.try_exists().map_err(|_| DriverQuotaFailureKind::ProbeFailed)? {
        return Err(UsageFailure::ModelTurn);
    }
    let result = run_usage(command);
    if result == Err(UsageFailure::ModelTurn) {
        crate::initial_prompt::write_private(&disabled, b"/usage started a model turn; verify CLI before removing")
            .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    }
    result
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::other("Kiro quota directory must not be a symlink"));
    }
    Ok(())
}

fn prepare_command(scratch: &Path, models: &Path, auth: Option<&Path>, binary: &Path) -> anyhow::Result<Command> {
    let home = scratch.join("process-home");
    let kiro = scratch.join("kiro-home");
    for path in [
        &home,
        &kiro.join("settings"),
        &scratch.join("workspace"),
        &scratch.join("runtime"),
        &scratch.join("dump"),
        &scratch.join("tmp"),
    ] {
        private_dir(path)?;
    }
    std::fs::write(kiro.join("settings/cli.json"), super::profile::CLI_SETTINGS_JSON)?;
    provision_credential_bridge(&home, auth)?;
    std::os::unix::fs::symlink(models, home.join(".semantic_search"))?;
    let environment = KiroProcessEnvironment::resolve(
        &home,
        &kiro,
        &scratch.join("runtime"),
        &scratch.join("dump"),
        &scratch.join("tmp"),
        binary.to_path_buf(),
    )?;
    let probe = write_probe_script(scratch)?;
    let mut command = probe_command(&probe, binary);
    command.current_dir(scratch.join("workspace")).stdin(Stdio::null());
    // The child inherits this allow-listed environment, including
    // TERM=xterm-256color; the V3 TUI does not render on a `dumb` terminal.
    environment.apply_allowlisted_to_command(&mut command);
    Ok(command)
}

fn write_probe_script(scratch: &Path) -> anyhow::Result<PathBuf> {
    let launcher = scratch.join("initial_prompt.py");
    let probe = scratch.join("quota_pty.py");
    crate::initial_prompt::write_private(&launcher, crate::initial_prompt::LAUNCHER.as_bytes())?;
    crate::initial_prompt::write_private(&probe, PTY_PROBE_SCRIPT.as_bytes())?;
    let driver = super::KiroDriver::default();
    let spec = driver.pane_monitor_spec().expect("Kiro terminal markers");
    let ready: Vec<_> = spec
        .agent_markers
        .iter()
        .filter(|marker| !spec.busy_markers.contains(marker))
        .collect();
    let config = serde_json::json!({
        "ready": ready,
        "starting": driver.launcher_starting_markers(),
        "blocking": spec.blocking_dialog_markers,
        "busy": spec.busy_markers,
    });
    crate::initial_prompt::write_private(&scratch.join("quota-pty.json"), &serde_json::to_vec(&config)?)?;
    Ok(probe)
}

fn probe_command(probe: &Path, binary: &Path) -> Command {
    let mut command = Command::new("python3");
    command
        .arg("-I")
        .arg(probe)
        .arg(probe.with_file_name("quota-pty.json"))
        .arg(binary)
        .args(["chat", "--v3", "--trust-workspace", "--trust-tools="]);
    command
}

fn run_usage(mut command: Command) -> Result<String, UsageFailure> {
    let output = super::environment::run_kiro_bounded(&mut command, PTY_PROBE_TIMEOUT)
        .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    if output.status.code() == Some(3) {
        return Err(UsageFailure::ModelTurn);
    }
    if !output.status.success() {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .to_ascii_lowercase();
        return Err(if [
            "not logged in",
            "not signed in",
            "kiro-cli login",
            "authentication",
            "unauthorized",
        ]
        .iter()
        .any(|marker| text.contains(marker))
        {
            DriverQuotaFailureKind::NotAuthenticated
        } else {
            DriverQuotaFailureKind::ProbeFailed
        }
        .into());
    }
    String::from_utf8(output.stdout).map_err(|_| UsageFailure::Quota(DriverQuotaFailureKind::Unparseable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_command_uses_private_paths_no_tools_and_explicit_v3() {
        let scratch = tempfile::tempdir().unwrap();
        let models = tempfile::tempdir().unwrap();
        let command = prepare_command(scratch.path(), models.path(), None, Path::new("/fixture/kiro-cli")).unwrap();
        assert_eq!(command.get_program(), std::ffi::OsStr::new("python3"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                std::ffi::OsStr::new("-I"),
                scratch.path().join("quota_pty.py").as_os_str(),
                scratch.path().join("quota-pty.json").as_os_str(),
                std::ffi::OsStr::new("/fixture/kiro-cli"),
                std::ffi::OsStr::new("chat"),
                std::ffi::OsStr::new("--v3"),
                std::ffi::OsStr::new("--trust-workspace"),
                std::ffi::OsStr::new("--trust-tools="),
            ]
        );
        assert_eq!(
            command.get_current_dir(),
            Some(scratch.path().join("workspace").as_path())
        );
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for (key, leaf) in [("HOME", "process-home"), ("KIRO_HOME", "kiro-home"), ("TMPDIR", "tmp")] {
            assert_eq!(
                env.get(std::ffi::OsStr::new(key)).copied().flatten(),
                Some(scratch.path().join(leaf).as_os_str())
            );
        }
        assert_eq!(env.get(std::ffi::OsStr::new("KIRO_API_KEY")).copied().flatten(), None);
        assert_eq!(
            env.get(std::ffi::OsStr::new("TERM")).copied().flatten(),
            Some(std::ffi::OsStr::new("xterm-256color"))
        );
        assert_eq!(
            std::fs::read_link(scratch.path().join("process-home/.semantic_search")).unwrap(),
            models.path()
        );
        assert!(scratch.path().join("initial_prompt.py").is_file());
        assert!(scratch.path().join("quota_pty.py").is_file());
    }

    #[test]
    fn cli_failures_are_typed_and_do_not_disclose_output() {
        for (message, expected) in [
            ("not logged in: secret", DriverQuotaFailureKind::NotAuthenticated),
            ("network failed: secret", DriverQuotaFailureKind::ProbeFailed),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "printf '%s' \"$1\" >&2; exit 1", "fixture", message]);
            let kind = run_usage(command).unwrap_err();
            assert_eq!(kind, UsageFailure::Quota(expected));
            assert!(
                !serde_json::to_string(&unavailable(expected))
                    .unwrap()
                    .contains("secret")
            );
        }
    }

    #[test]
    fn successful_command_output_reaches_the_quota_parser() {
        let mut command = Command::new("/bin/echo");
        command
            .arg("Estimated Usage | resets on 2027-01-01 | KIRO POWER\nCredits (20.07 of 9326 covered in plan), 0.2%");
        let output = run_usage(command).unwrap();
        assert!(matches!(
            boss_engine_driver_quota::kiro::parse_usage(&output),
            DriverQuotaOutcome::Reading(_)
        ));
        assert_eq!(KiroQuotaProbe.driver(), "kiro");
    }

    #[test]
    fn pty_probe_renders_and_parses_a_v3_usage_panel() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = tempfile::tempdir().unwrap();
        let probe = write_probe_script(scratch.path()).unwrap();
        let fake = scratch.path().join("fake-kiro-cli");
        std::fs::write(&fake, FAKE_V3_TUI).unwrap();
        let mut permissions = std::fs::metadata(&fake).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake, permissions).unwrap();

        let mut command = probe_command(&probe, &fake);
        command.current_dir(scratch.path()).stdin(Stdio::null());
        let output = run_usage(command).unwrap();
        let DriverQuotaOutcome::Reading(reading) = boss_engine_driver_quota::kiro::parse_usage(&output) else {
            panic!("expected V3 TUI reading, got {output:?}");
        };
        assert_eq!(reading.used_percent, 27.9);
        assert_eq!(reading.resets_at_text.as_deref(), Some("2027-01-01"));
        assert_eq!(reading.windows[0].label, "Plan credits (2597.52 of 9326)");
    }

    #[test]
    fn pty_probe_refuses_login_and_approval_dialogs_without_typing() {
        for dialog in ["You are not logged in. Login now?", "requires approval"] {
            let (scratch, command) = fake_probe(
                &format!("os.write(1, b'ask a question or describe a task\\r\\n' + {dialog:?}.encode())\n"),
                false,
            );
            assert_eq!(
                run_usage(command),
                Err(UsageFailure::Quota(if dialog.contains("logged in") {
                    DriverQuotaFailureKind::NotAuthenticated
                } else {
                    DriverQuotaFailureKind::ProbeFailed
                }))
            );
            assert_eq!(std::fs::read(scratch.path().join("received")).unwrap(), b"");
        }
    }

    #[test]
    fn unrecognized_screen_times_out_without_typing() {
        let (scratch, command) = fake_probe("os.write(1, b'Unknown screen')\n", false);
        assert_eq!(
            run_usage(command),
            Err(UsageFailure::Quota(DriverQuotaFailureKind::ProbeFailed))
        );
        assert_eq!(std::fs::read(scratch.path().join("received")).unwrap(), b"");
    }

    #[test]
    fn model_turn_stops_the_probe_and_disables_subsequent_samples() {
        let (scratch, command) = fake_probe("", true);
        assert_eq!(guarded_usage(scratch.path(), command), Err(UsageFailure::ModelTurn));
        let received = std::fs::read(scratch.path().join("received")).unwrap();
        assert!(received.windows(6).any(|part| part == b"/usage"));
        let command = Command::new("/must-not-be-started");
        assert_eq!(guarded_usage(scratch.path(), command), Err(UsageFailure::ModelTurn));
    }

    fn fake_probe(screen: &str, model_turn: bool) -> (tempfile::TempDir, Command) {
        use std::os::unix::fs::PermissionsExt;
        let scratch = tempfile::tempdir().unwrap();
        let probe = write_probe_script(scratch.path()).unwrap();
        let config_path = scratch.path().join("quota-pty.json");
        let mut config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config["deadline_seconds"] = serde_json::json!(2.0);
        std::fs::write(config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let fake = scratch.path().join("fake-kiro");
        let initial = if model_turn {
            "os.write(1, b'ask a question or describe a task')"
        } else {
            ""
        };
        std::fs::write(
            &fake,
            format!(
                r#"#!/usr/bin/env python3
import os, tty, time
tty.setraw(0)
open("received", "wb").close()
os.write(1, b"\x1b[?2004h")
{initial}
{screen}
with open("received", "wb", buffering=0) as record:
    received = b""
    while True:
        chunk = os.read(0, 1024)
        record.write(chunk)
        received += chunk
        if b"\r" in received:
            os.write(1, b"\r\nKiro is working")
            time.sleep(30)
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = probe_command(&probe, &fake);
        command.current_dir(scratch.path()).stdin(Stdio::null());
        (scratch, command)
    }

    const FAKE_V3_TUI: &str = r#"#!/usr/bin/env python3
import os, tty, time

tty.setraw(0)
os.write(1, b"\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[Hask a question or describe a task\r\n")
received = b""
while b"/usage" not in received:
    chunk = os.read(0, 1024)
    if not chunk:
        break
    received += chunk
lines = [
    " Estimated Usage | resets on 2027-01-01 | KIRO POWER",
    " Credits (2597.52 of 9326 covered in plan)",
    " ██████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ 27.9%",
    " Additional credits",
    " Add-on credits available for purchase",
    " Bonus credits",
    " Trial credits: 0/500 credits used, expires in 356 days",
    " To manage your plan or purchase add-on credits navigate to app.kiro.dev/account/usage",
    " esc to close   Tab to switch to /context",
]
out = b"\x1b[2J\x1b[H"
for row, line in enumerate(lines, 1):
    out += f"\x1b[{row};1H".encode() + line.encode()
os.write(1, out)
while True:
    os.write(1, b"\x1b[?25l\x1b[?25h")
    time.sleep(0.2)
"#;
}
