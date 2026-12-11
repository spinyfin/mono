//! Out-of-band account usage through Kiro V3's interactive local `/usage`
//! panel in a private PTY. V3 headless `/usage` is a model prompt and must
//! never be used here; KAS's ACP `initialize` advertises no account-usage
//! extension method.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
            Ok(Err(kind)) => unavailable(kind),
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

fn usage() -> Result<String, DriverQuotaFailureKind> {
    let root = kiro_homes_root().join("quota-probe");
    crate::runtime_location::outside_checkout(&root).map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    private_dir(&root).map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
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
    run_usage(command)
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
    // The child inherits this allow-listed environment. TERM stays
    // xterm-256color: the V3 TUI cannot render on the `dumb` terminal the
    // headless V2 probe used.
    environment.apply_allowlisted_to_command(&mut command);
    Ok(command)
}

fn write_probe_script(scratch: &Path) -> anyhow::Result<PathBuf> {
    let launcher = scratch.join("initial_prompt.py");
    let probe = scratch.join("quota_pty.py");
    crate::initial_prompt::write_private(&launcher, crate::initial_prompt::LAUNCHER.as_bytes())?;
    crate::initial_prompt::write_private(&probe, PTY_PROBE_SCRIPT.as_bytes())?;
    Ok(probe)
}

fn probe_command(probe: &Path, binary: &Path) -> Command {
    let mut command = Command::new("python3");
    command
        .arg("-I")
        .arg(probe)
        .arg(binary)
        .args(["chat", "--v3", "--trust-workspace", "--trust-tools="]);
    command
}

fn run_usage(mut command: Command) -> Result<String, DriverQuotaFailureKind> {
    let output = super::environment::run_kiro_bounded(&mut command, PTY_PROBE_TIMEOUT)
        .map_err(|_| DriverQuotaFailureKind::ProbeFailed)?;
    if !output.status.success() {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .to_ascii_lowercase();
        return Err(
            if [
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
            },
        );
    }
    String::from_utf8(output.stdout).map_err(|_| DriverQuotaFailureKind::Unparseable)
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
            assert_eq!(kind, expected);
            assert!(!serde_json::to_string(&unavailable(kind)).unwrap().contains("secret"));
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
