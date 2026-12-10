//! Out-of-band account usage through Kiro's V2 local slash-command handler.
//! V3 headless `/usage` is a model prompt and must never be used here.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use boss_engine_driver_quota::DriverQuotaProbe;
use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome};

use super::environment::{KiroProcessEnvironment, qualify_kiro_binary};
use super::home::{
    kiro_homes_root, provision_credential_bridge, resolve_host_kiro_auth_dir, validate_credential_bridge,
};

pub struct KiroQuotaProbe;

#[async_trait::async_trait]
impl DriverQuotaProbe for KiroQuotaProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_KIRO
    }

    fn timeout(&self) -> Option<Duration> {
        // A first V2 launch initializes its semantic model cache before /usage.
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
        _ => "Could not read Kiro credits with kiro-cli chat --v2 --no-interactive /usage",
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
    let mut command = Command::new(binary);
    command
        .args(["chat", "--v2", "--no-interactive", "--trust-tools=", "/usage"])
        .current_dir(scratch.join("workspace"))
        .stdin(Stdio::null());
    environment.apply_allowlisted_to_command(&mut command);
    command.env("TERM", "dumb");
    Ok(command)
}

fn run_usage(mut command: Command) -> Result<String, DriverQuotaFailureKind> {
    let output = super::environment::run_kiro_bounded(&mut command, Duration::from_secs(50))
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
    fn usage_command_uses_private_paths_no_tools_and_explicit_v2() {
        let scratch = tempfile::tempdir().unwrap();
        let models = tempfile::tempdir().unwrap();
        let command = prepare_command(scratch.path(), models.path(), None, Path::new("/fixture/kiro-cli")).unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["chat", "--v2", "--no-interactive", "--trust-tools=", "/usage"]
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
            std::fs::read_link(scratch.path().join("process-home/.semantic_search")).unwrap(),
            models.path()
        );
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
}
