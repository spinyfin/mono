//! The explicit `--local` fallback: run the installed, version-pinned capture
//! runner on this machine after the engine has authorized it.
//!
//! An administrator installs the runner and the descriptor that pins it by
//! digest. This command never builds, downloads or searches `PATH` for one.

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use boss_protocol::{CaptureArtifact, CaptureJobState, CaptureJobView};
use serde::Deserialize;
use serde_json::Value;
use tokio::signal::unix::Signal;

use crate::CliError;
use crate::capture::{EXIT_CONFIG, EXIT_INCOMPLETE, EXIT_UNAVAILABLE, fail};

pub(crate) const DESCRIPTOR: &str = "/opt/capture/local-runner.json";
pub(crate) const RUNNER_LOG: &str = "runner.log";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// How long to wait for the runner to clean up after Ctrl-C.
const CANCEL_WAIT: Duration = Duration::from_secs(90);

#[derive(Debug, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
struct Descriptor {
    version: String,
    /// Lowercase `owner/repo` the runner's private Cube pool was set up for.
    repository: String,
    /// That repository's name in the private pool.
    cube_repo: String,
    runner: PathBuf,
    runner_sha256: String,
    service_root: PathBuf,
    cube: PathBuf,
    bazel: PathBuf,
    jj: PathBuf,
}

#[derive(Debug)]
pub(crate) struct Runner(Descriptor);

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct LocalJob<'a> {
    pub(crate) request_id: &'a str,
    pub(crate) revision: &'a str,
    pub(crate) plan_json: &'a [u8],
    /// PNG names the plan declares.
    pub(crate) outputs: &'a [String],
    pub(crate) deadline: Duration,
    /// Tighter bound on the build alone.
    pub(crate) build_deadline: Duration,
}

/// The outcome in the same shape a remote job has. Artifacts are read from
/// `files`, which lives as long as this value.
pub(crate) struct LocalRun {
    pub(crate) job: CaptureJobView,
    pub(crate) files: tempfile::TempDir,
    /// The runner's own directory for this job, which holds its record.
    pub(crate) job_root: PathBuf,
}

/// A regular file only `owner` can change, in a directory only `owner` can change.
fn check_ownership(path: &Path, owner: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let shown = path.display();
    let meta = fs::symlink_metadata(path).map_err(|error| format!("{shown}: {error}"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{shown} has no parent directory"))?;
    let parent = fs::metadata(parent).map_err(|error| format!("{shown}: {error}"))?;
    if !meta.is_file()
        || [&meta, &parent]
            .iter()
            .any(|m| m.uid() != owner || m.mode() & 0o022 != 0)
    {
        return Err(format!(
            "{shown} must be a regular file that only its administrator can change"
        ));
    }
    Ok(())
}

impl Runner {
    /// The installed runner for `repository`, or why there is none to trust.
    /// `owner` is the user id that must own the installation (root).
    pub(crate) fn installed(descriptor: &Path, owner: u32, repository: &str) -> Result<Self, String> {
        check_ownership(descriptor, owner)?;
        let parsed: Descriptor = fs::read(descriptor)
            .map_err(|error| error.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
            .map_err(|error| format!("{}: {error}", descriptor.display()))?;
        if parsed.repository != repository {
            return Err(format!("the installed runner is set up for {}", parsed.repository));
        }
        let tools = [
            &parsed.runner,
            &parsed.service_root,
            &parsed.cube,
            &parsed.bazel,
            &parsed.jj,
        ];
        if tools.iter().any(|path| !path.is_absolute()) {
            return Err(format!("{} must name absolute paths", descriptor.display()));
        }
        check_ownership(&parsed.runner, owner)?;
        let bytes = fs::read(&parsed.runner).map_err(|error| error.to_string())?;
        if capture_protocol::sha256_hex(&bytes) != parsed.runner_sha256 {
            return Err(format!(
                "{} does not match the digest pinned for version {}",
                parsed.runner.display(),
                parsed.version
            ));
        }
        Ok(Self(parsed))
    }

    pub(crate) fn version(&self) -> &str {
        &self.0.version
    }

    /// Run one job to completion. Ctrl-C asks the runner to cancel and waits a
    /// bounded time for its cleanup.
    pub(crate) async fn run(&self, job: &LocalJob<'_>, interrupted: &mut Signal) -> Result<LocalRun, CliError> {
        let descriptor = &self.0;
        let files = tempfile::Builder::new()
            .prefix("boss-capture-local-")
            .tempdir()
            .map_err(CliError::internal)?;
        let plan = files.path().join("plan.json");
        fs::write(&plan, job.plan_json).map_err(CliError::internal)?;
        let log_path = files.path().join("runner.full.log");
        let log = fs::File::create(&log_path).map_err(CliError::internal)?;

        let mut command = tokio::process::Command::new(&descriptor.runner);
        command
            .arg("run-once")
            .arg("--service-root")
            .arg(&descriptor.service_root)
            .args(["--job", job.request_id])
            .args(["--repo", &descriptor.cube_repo])
            .args(["--revision", job.revision])
            .arg("--plan")
            .arg(&plan)
            .args(["--deadline-seconds", &job.deadline.as_secs().clamp(1, 7200).to_string()])
            .args([
                "--build-deadline-seconds",
                &job.build_deadline.as_secs().clamp(1, 7200).to_string(),
            ])
            .arg("--cube")
            .arg(&descriptor.cube)
            .arg("--bazel")
            .arg(&descriptor.bazel)
            .arg("--jj")
            .arg(&descriptor.jj)
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(CliError::internal)?)
            .stderr(log);
        // Its own process group, so a terminal Ctrl-C reaches only this
        // command and the runner is cancelled in a way that still cleans up.
        std::os::unix::process::CommandExt::process_group(command.as_std_mut(), 0);
        let mut child = command
            .spawn()
            .map_err(|error| fail(EXIT_CONFIG, format!("cannot start the installed runner: {error}")))?;

        let job_root = descriptor.service_root.join("jobs").join(job.request_id);
        let mut cancelled = false;
        let status = tokio::select! {
            status = child.wait() => Some(status.map_err(CliError::internal)?),
            _ = interrupted.recv() => {
                cancelled = true;
                eprintln!("Cancelling the local capture and waiting for cleanup...");
                tokio::time::timeout(CANCEL_WAIT, cancel(&job_root, &mut child)).await.ok().flatten()
            }
        };

        write_bounded_log(&log_path, &files.path().join(RUNNER_LOG)).map_err(CliError::internal)?;
        let record: Option<Value> = fs::read(job_root.join("ownership.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(record) = record else {
            if cancelled {
                return Ok(LocalRun {
                    job: view(job, CaptureJobState::Cancelled, status.is_some()),
                    files,
                    job_root,
                });
            }
            let output = fs::read_to_string(files.path().join(RUNNER_LOG)).unwrap_or_default();
            let code = if output.contains("host busy") || output.contains("host unavailable") {
                EXIT_UNAVAILABLE
            } else {
                EXIT_CONFIG
            };
            return Err(fail(
                code,
                format!("the local runner did not start the job: {}", output.trim()),
            ));
        };

        let cleanup_failure = record["cleanup_failure"].as_str().map(str::to_owned);
        let failure = record["failure"].as_str().map(str::to_owned);
        let cleaned = status.is_some() && record["phase"] == "Complete" && cleanup_failure.is_none();
        let state = if cancelled {
            CaptureJobState::Cancelled
        } else if failure.is_some() || !status.is_some_and(|status| status.success()) {
            CaptureJobState::Failed
        } else {
            CaptureJobState::Succeeded
        };
        let mut result = view(job, state, cleaned);
        result.original_failure = failure;
        result.cleanup_failure = cleanup_failure;
        if state == CaptureJobState::Failed && !cleaned && result.original_failure.is_none() {
            return Err(fail(
                EXIT_INCOMPLETE,
                format!(
                    "the local runner stopped without finishing cleanup: {}",
                    job_root.display()
                ),
            ));
        }
        result.phase = record["timeline"].as_array().and_then(|timeline| {
            timeline.iter().rev().find_map(|mark| {
                let step = mark["step"].as_str()?;
                ["Preparing", "Building", "Capturing"]
                    .contains(&step)
                    .then(|| step.to_ascii_lowercase())
            })
        });
        // Images from a failed or cancelled run are listed but not kept.
        for name in job.outputs {
            let source = job_root.join("output").join(name);
            if !fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let bytes = fs::read(&source).map_err(CliError::internal)?;
            fs::write(files.path().join(name), &bytes).map_err(CliError::internal)?;
            result
                .artifacts
                .push(artifact(name, &bytes, state == CaptureJobState::Succeeded));
        }
        let log = fs::read(files.path().join(RUNNER_LOG)).map_err(CliError::internal)?;
        result.artifacts.push(artifact(RUNNER_LOG, &log, true));
        Ok(LocalRun {
            job: result,
            files,
            job_root,
        })
    }
}

/// Write the runner's cancel marker once its job exists, then wait for it.
async fn cancel(job_root: &Path, child: &mut tokio::process::Child) -> Option<std::process::ExitStatus> {
    let marker = job_root.join("cancel.json");
    loop {
        if job_root.is_dir() && !marker.exists() {
            let partial = job_root.join("cancel.json.partial");
            if fs::write(&partial, "\"cancelled by the requester\"").is_ok() {
                let _ = fs::rename(&partial, &marker);
            }
        }
        match tokio::time::timeout(Duration::from_millis(200), child.wait()).await {
            Ok(status) => return status.ok(),
            Err(_) => continue,
        }
    }
}

fn view(job: &LocalJob<'_>, state: CaptureJobState, cleanup_verified: bool) -> CaptureJobView {
    CaptureJobView::builder()
        .cleanup_verified(cleanup_verified)
        .cursor(0_u64)
        .fallback_eligible(false)
        .request_id(job.request_id)
        .state(state)
        .build()
}

fn artifact(name: &str, bytes: &[u8], complete: bool) -> CaptureArtifact {
    CaptureArtifact::builder()
        .complete(complete)
        .name(name)
        .sha256(capture_protocol::sha256_hex(bytes))
        .size(bytes.len() as u64)
        .build()
}

/// Keep the end of the runner's output, where its errors are.
fn write_bounded_log(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut file = fs::File::open(from)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(MAX_LOG_BYTES)))?;
    let mut tail = Vec::new();
    file.take(MAX_LOG_BYTES).read_to_end(&mut tail)?;
    fs::write(to, tail)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use tokio::signal::unix::{SignalKind, signal};

    use super::*;

    /// Stands in for the installed runner: publishes a finished job record and
    /// one output beneath the service root it is given.
    const FAKE_RUNNER: &str = r#"#!/bin/sh
root="$3/jobs/$5"
mkdir -p "$root/output"
printf image > "$root/output/default.png"
printf '{"phase":"Complete","failure":null,"cleanup_failure":null,"timeline":[{"step":"Capturing"}]}' > "$root/ownership.json"
"#;

    fn install(dir: &Path, runner_body: &str, digest_of: &str) -> (PathBuf, u32) {
        let runner = dir.join("capture-runner");
        fs::write(&runner, runner_body).unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o700)).unwrap();
        let descriptor = dir.join("local-runner.json");
        let content = serde_json::json!({
            "version": "1.2.3",
            "repository": "acme/widgets",
            "cube_repo": "widgets",
            "runner": runner,
            "runner_sha256": capture_protocol::sha256_hex(digest_of.as_bytes()),
            "service_root": dir.join("service"),
            "cube": "/opt/capture/cube",
            "bazel": "/opt/capture/bazel",
            "jj": "/opt/capture/jj",
        });
        fs::write(&descriptor, content.to_string()).unwrap();
        fs::set_permissions(&descriptor, fs::Permissions::from_mode(0o600)).unwrap();
        (descriptor, fs::metadata(dir).unwrap().uid())
    }

    #[test]
    fn only_a_pinned_administrator_owned_runner_for_this_repository_is_trusted() {
        let temp = tempfile::tempdir().unwrap();
        let (descriptor, owner) = install(temp.path(), FAKE_RUNNER, FAKE_RUNNER);
        assert_eq!(
            Runner::installed(&descriptor, owner, "acme/widgets").unwrap().version(),
            "1.2.3"
        );
        assert!(Runner::installed(&descriptor, owner + 1, "acme/widgets").is_err());
        assert!(Runner::installed(&descriptor, owner, "acme/other").is_err());
        assert!(Runner::installed(&temp.path().join("absent"), owner, "acme/widgets").is_err());

        fs::set_permissions(&descriptor, fs::Permissions::from_mode(0o620)).unwrap();
        assert!(Runner::installed(&descriptor, owner, "acme/widgets").is_err());

        let (descriptor, owner) = install(temp.path(), FAKE_RUNNER, "another build");
        let refused = Runner::installed(&descriptor, owner, "acme/widgets").unwrap_err();
        assert!(refused.contains("does not match the digest"), "{refused}");
    }

    #[tokio::test]
    async fn a_completed_local_job_reports_its_verified_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let (descriptor, owner) = install(temp.path(), FAKE_RUNNER, FAKE_RUNNER);
        let runner = Runner::installed(&descriptor, owner, "acme/widgets").unwrap();
        let outputs = ["default.png".to_owned()];
        let job = LocalJob::builder()
            .request_id("job-1")
            .revision("0000000000000000000000000000000000000000")
            .plan_json(b"{}")
            .outputs(&outputs)
            .deadline(Duration::from_secs(60))
            .build_deadline(Duration::from_secs(30))
            .build();
        let mut interrupted = signal(SignalKind::interrupt()).unwrap();
        let run = runner.run(&job, &mut interrupted).await.unwrap();
        assert_eq!(run.job.state, CaptureJobState::Succeeded);
        assert!(run.job.cleanup_verified);
        let names: Vec<_> = run.job.artifacts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["default.png", RUNNER_LOG]);
        assert_eq!(fs::read(run.files.path().join("default.png")).unwrap(), b"image");
    }
}
