//! Standalone probe arguments and shared catalogue evidence retention.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, ensure};
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use serde_json::json;

use super::environment::{AGY_VERSION_TIMEOUT, AgyProcessEnvironment, run_agy_bounded};
use super::home::{self, AgyRuntimeState};
use crate::ExecutionWorkspaceKind;

pub struct ProbeArgs {
    pub directory: PathBuf,
    pub model: Option<String>,
    pub kind: ExecutionWorkspaceKind,
}

impl ProbeArgs {
    /// Validate the entire command line before creating any evidence or homes.
    pub fn parse(args: impl IntoIterator<Item = OsString>, allow_scratch: bool) -> anyhow::Result<Self> {
        let mut args = args.into_iter();
        let directory = PathBuf::from(args.next().context("missing evidence directory")?);
        ensure!(directory.is_absolute(), "evidence directory must be absolute");
        let mut model = None;
        let mut scratch = false;
        while let Some(arg) = args.next() {
            if arg == "--model" && model.is_none() {
                let value = args.next().context("--model requires a vendor model ID")?;
                let value = value
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("model ID must be UTF-8"))?;
                ensure!(
                    !value.is_empty() && !value.starts_with('-') && !value.chars().any(char::is_whitespace),
                    "--model requires a vendor model ID"
                );
                model = Some(value);
            } else if arg == "--scratch" && allow_scratch && !scratch {
                scratch = true;
            } else {
                anyhow::bail!("unsupported or repeated argument: {arg:?}");
            }
        }
        Ok(Self {
            directory,
            model,
            kind: if scratch {
                ExecutionWorkspaceKind::Scratch
            } else {
                ExecutionWorkspaceKind::Cube
            },
        })
    }
}

pub(super) fn apply_model(command: &mut Command, model: Option<&str>) {
    if let Some(model) = model {
        command.args(["--model", model]);
    }
}

pub(super) fn write_private_evidence(path: &Path, bytes: impl AsRef<[u8]>) -> anyhow::Result<()> {
    crate::runtime_location::outside_checkout(path.parent().context("evidence parent directory")?)?;
    home::check_private_entry(path.parent().context("evidence parent directory")?)?;
    home::check_private_entry(path)?;
    crate::initial_prompt::write_private(path, bytes.as_ref())
}

pub(super) fn write_output(evidence: &Path, name: &str, output: &Output) -> anyhow::Result<()> {
    for (suffix, bytes) in [("stdout.txt", &output.stdout), ("stderr.txt", &output.stderr)] {
        let path = evidence.join(format!("{name}-{suffix}"));
        write_private_evidence(
            &path,
            boss_engine_live_status_redact::redact_text(&String::from_utf8_lossy(bytes)).as_bytes(),
        )?;
    }
    let path = evidence.join(format!("{name}-exit.txt"));
    write_private_evidence(&path, format!("{}\n", output.status))?;
    Ok(())
}

const CONTROL_DIAGNOSTICS: [&str; 6] = [
    "models-stdout.txt",
    "models-stderr.txt",
    "models-exit.txt",
    "agy-models-probe.log",
    "credential-files-provisioned.json",
    "credential-files-after-probe.json",
];

pub(super) fn retain_control_diagnostics(evidence: &Path, control_dir: &Path) -> anyhow::Result<Vec<&'static str>> {
    let mut retained = Vec::new();
    for name in CONTROL_DIAGNOSTICS {
        let source = control_dir.join(name);
        if source.exists() {
            write_private_evidence(
                &evidence.join(name),
                boss_engine_live_status_redact::redact_text(&fs::read_to_string(&source)?),
            )?;
            retained.push(name);
        }
    }
    Ok(retained)
}

/// Copy any redacted control-dir diagnostics into `evidence` before the
/// transient probe runtime is removed on provisioning failure.
pub(super) fn retain_provision_failure(evidence: &Path, run_id: &str, error: anyhow::Error) -> anyhow::Error {
    let retained =
        home::control_dir_for_run(run_id).and_then(|control_dir| retain_control_diagnostics(evidence, &control_dir));
    match retained {
        Ok(files) if !files.is_empty() => error.context(format!(
            "retained redacted provisioning diagnostics in {}: {}",
            evidence.display(),
            files.join(", ")
        )),
        Ok(_) => error,
        Err(copy_error) => error.context(format!(
            "failed to retain provisioning diagnostics in {}: {copy_error:#}",
            evidence.display()
        )),
    }
}

/// Reuse the provisioning catalogue and its authentication check. Quota homes
/// normally skip that request, so only the standalone diagnostic adds it.
pub(super) fn metadata(evidence: &Path, runtime: &AgyRuntimeState) -> anyhow::Result<()> {
    let environment = AgyProcessEnvironment::resolve(
        &runtime.process_home,
        &runtime.log_file,
        &runtime.session_settings_path,
        runtime.agy_binary.clone(),
    )?;
    let mut version = Command::new(&runtime.agy_binary);
    environment.apply_to_command(&mut version);
    let version = run_agy_bounded(version.arg("--version"), AGY_VERSION_TIMEOUT)?;
    write_output(evidence, "version", &version)?;
    write_private_evidence(
        &evidence.join("version.txt"),
        boss_engine_live_status_redact::redact_text(&String::from_utf8_lossy(&version.stdout)),
    )?;
    ensure!(version.status.success(), "agy --version failed");
    let binary = fs::read(&runtime.agy_binary).context("reading the agy binary for hashing")?;
    let digest = sha256_hex_prefixed(&binary);
    write_private_evidence(
        &evidence.join("binary-sha256.txt"),
        format!("{}\n", digest.strip_prefix("sha256:").context("SHA-256 prefix")?),
    )?;
    let catalogue = if runtime.control_dir.join("models-stdout.txt").exists() {
        Ok(())
    } else {
        home::probe_agy_models(&environment).and_then(|()| {
            home::restore_private_cli_settings_after_cli_start(&runtime.process_home, &runtime.workspace_path)
        })
    };
    let retained = retain_control_diagnostics(evidence, &runtime.control_dir)?;
    match catalogue {
        Ok(()) => Ok(()),
        Err(error) if !retained.is_empty() => Err(error.context(format!(
            "retained redacted provisioning diagnostics in {}: {}",
            evidence.display(),
            retained.join(", ")
        ))),
        Err(error) => Err(error),
    }
}

/// Only native planner records establish which model ran. Catalogue entries,
/// prompt text and the requested flag cannot establish observed identity.
pub(super) fn model_identity(
    evidence: &Path,
    home: Option<&Path>,
    requested: Option<&str>,
) -> anyhow::Result<BTreeSet<String>> {
    let mut observed = BTreeSet::new();
    if let Some(home) = home {
        collect_models(&home::brain_link(home), evidence, &mut observed)?;
    }
    let status = if observed.is_empty() {
        "unobserved"
    } else if requested.is_none() {
        "observed"
    } else if observed.len() == 1 && observed.contains(requested.unwrap()) {
        "matched"
    } else {
        "mismatched"
    };
    write_private_evidence(
        &evidence.join("model-selection.json"),
        serde_json::to_vec_pretty(&json!({
            "requested": requested, "observed": observed, "status": status,
            "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn",
        }))?,
    )?;
    Ok(observed)
}

fn collect_models(directory: &Path, evidence: &Path, models: &mut BTreeSet<String>) -> anyhow::Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            collect_models(&entry.path(), evidence, models)?;
        } else if entry.file_type()?.is_file() && entry.file_name() == "transcript_full.jsonl" {
            let text = fs::read_to_string(entry.path())?;
            for line in text.lines() {
                let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if row["type"] == "PLANNER_RESPONSE"
                    && row.get("source").is_none_or(|source| source == "MODEL")
                    && let Some(model) = row["model"].as_str().filter(|model| !model.is_empty())
                {
                    models.insert(model.to_owned());
                }
            }
            // Quota containers are removed after reading; preserve native evidence too.
            let captures = evidence.join("observed-transcripts");
            home::check_private_entry(&captures)?;
            fs::create_dir_all(&captures)?;
            let index = fs::read_dir(&captures)?.count();
            write_private_evidence(
                &captures.join(format!("{index}.jsonl")),
                boss_engine_live_status_redact::redact_text(&text),
            )?;
        }
    }
    Ok(())
}

pub(super) fn verify_model(requested: Option<&str>, observed: &BTreeSet<String>) -> anyhow::Result<()> {
    if let Some(requested) = requested {
        ensure!(
            observed.len() == 1 && observed.contains(requested),
            "requested model was not exclusively observed; see model-selection.json"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "probe_capture_tests.rs"]
mod tests;
