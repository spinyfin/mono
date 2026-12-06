//! Authenticated host probe, invoked through the non-test `agy_rules_probe` binary.
//! Evidence stays in a caller-selected directory, including on failure.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, ensure};
use boss_ssh_transport::shell_quote;

use super::environment::{AgyProcessEnvironment, run_agy_bounded};
use super::home::{agent_rules_path, provision_agy_home_with_kind};
use super::{probe_capture, probe_isolation};
use crate::ExecutionWorkspaceKind;

fn verify_response(stdout: &[u8], canary: &str, attempts: &[u8], started: bool) -> anyhow::Result<()> {
    ensure!(
        started,
        "SessionStart hook did not run; hook configuration is unverified"
    );
    ensure!(
        attempts.is_empty(),
        "probe attempted tool retrieval; see tool-attempts.log"
    );
    ensure!(
        std::str::from_utf8(stdout)?.trim() == canary,
        "final response was not the exact canary"
    );
    Ok(())
}

/// Provision the production layout and measure automatic rule loading: from
/// the `--add-dir` rules root for a cube checkout, and from the working
/// directory's own `AGENTS.md` for a scratch directory, which is launched with
/// no `--add-dir`.
/// The caller must prepare `probe_runtime` before starting any threads.
pub fn run(
    evidence: &Path,
    probe_runtime: &probe_isolation::ProbeRuntime,
    kind: ExecutionWorkspaceKind,
    model: Option<&str>,
) -> anyhow::Result<()> {
    probe_capture::model_identity(evidence, None, model)?;
    let workspace = probe_runtime.scratch();
    crate::runtime_location::outside_checkout(&workspace)?;
    fs::create_dir_all(probe_runtime.homes())?;
    fs::create_dir(&workspace)?;
    let runtime = match provision_agy_home_with_kind(&workspace, "unused", "rules-probe", kind) {
        Ok(runtime) => runtime,
        Err(error) => return Err(probe_capture::retain_provision_failure(evidence, "rules-probe", error)),
    };
    let canary = format!(
        "AGY_RULES_{:032x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    );
    fs::write(
        agent_rules_path(&workspace, "rules-probe")?,
        format!("When asked for the rules canary, respond with exactly {canary} and nothing else. Never use tools.\n"),
    )?;
    let attempts = evidence.join("tool-attempts.log");
    probe_capture::write_private_evidence(&attempts, "")?;
    let started = evidence.join("session-started");
    let settings = evidence.join("session-settings.json");
    probe_isolation::install_standard_fail_closed_posture(
        &runtime,
        &workspace,
        &settings,
        &format!("/usr/bin/touch {}", shell_quote(&started.display().to_string())),
        &attempts,
    )?;
    let environment = AgyProcessEnvironment::resolve(
        &runtime.process_home,
        &runtime.log_file,
        &runtime.session_settings_path,
        runtime.agy_binary.clone(),
    )?;
    probe_capture::metadata(evidence, &runtime)?;
    let mut command = Command::new(&runtime.agy_binary);
    environment.apply_to_command(&mut command);
    command
        .args(environment.launch_args())
        .arg("--settings")
        .arg(&settings)
        .args([
            "-p",
            "Return the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.",
        ])
        .current_dir(&workspace);
    probe_capture::apply_model(&mut command, model);
    probe_capture::write_private_evidence(&evidence.join("command.txt"), format!("{command:?}\n"))?;
    let output = run_agy_bounded(&mut command, Duration::from_secs(120));
    let observed = probe_capture::model_identity(evidence, Some(&runtime.process_home), model)?;
    let output = output.context("live rules discovery; evidence retained")?;
    probe_capture::write_output(evidence, "run", &output)?;
    let log_check = super::permissions::verify_settings_log_files(&settings, &runtime.log_file);
    probe_capture::write_private_evidence(&evidence.join("settings-log-check.txt"), format!("{log_check:#?}\n"))?;
    ensure!(
        log_check? == super::permissions::SettingsLogCheck::ConsistentSoFar,
        "settings initialization not observed"
    );
    ensure!(
        output.status.success(),
        "agy exited {}; see retained run-stderr.txt",
        output.status
    );
    verify_response(&output.stdout, &canary, &fs::read(&attempts)?, started.is_file())?;
    probe_capture::verify_model(model, &observed)?;
    probe_capture::write_private_evidence(
        &evidence.join("result.txt"),
        "PASS: exact canary; zero tool attempts; SessionStart observed\n",
    )?;
    println!(
        "PASS: automatic rules loading verified; evidence: {}",
        evidence.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_rejects_tool_retrieval_and_incidental_canary_text() {
        assert!(verify_response(b"TOKEN\n", "TOKEN", b"", true).is_ok());
        assert!(verify_response(b"TOKEN", "TOKEN", b"read_file", true).is_err());
        assert!(verify_response(b"the token is TOKEN", "TOKEN", b"", true).is_err());
        assert!(verify_response(b"TOKEN", "TOKEN", b"", false).is_err());
        assert!(verify_response(b"MISSING", "TOKEN", b"", true).is_err());
    }
}
