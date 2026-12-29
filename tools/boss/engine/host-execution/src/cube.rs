//! Shared implementation of the `cube` CLI command surface.
//!
//! Both the hub's local cube client (which
//! shells out to a local `cube` binary) and
//! the SSH adapter (which runs `cube`
//! over SSH on a remote host) need to invoke the same handful of cube
//! subcommands — `repo ensure`, `workspace lease`, `change create`,
//! `workspace release/status/heartbeat/force-release/list`, and `repo list`.
//!
//! Each of those is identical apart from the transport used to actually run
//! the command and collect its JSON output. To avoid maintaining two copies
//! of the argument-building and JSON-decoding logic, the command bodies live
//! here as free functions generic over a [`CubeJsonTransport`], and the two
//! `impl` blocks become thin wrappers that delegate to these helpers.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::Deserialize;

use crate::types::{CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus};

/// Cadence between lease heartbeat passes, hub and spoke alike. Deliberately
/// far below [`LEASE_TTL_SECS`] so many consecutive missed beats are tolerated.
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(300);

/// TTL (seconds) every heartbeat asks cube to set. Matches cube's own
/// default of 24 h (`DEFAULT_LEASE_TTL_SECS`) and is passed explicitly so the
/// interval-much-less-than-TTL relationship is owned here. A short TTL would
/// let cube's sweep free the workspace of a live worker during a daemon
/// outage or host sleep.
pub const LEASE_TTL_SECS: u64 = 86400;

/// Local CLI transport. Configuration belongs to the host, never to wire input.
#[derive(Clone)]
pub struct LocalCube {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Extra environment for the `cube` process, such as engine kill
    /// switches cube reads.
    pub env: Vec<(String, String)>,
}

impl LocalCube {
    pub async fn run(&self, args: &[&str]) -> Result<serde_json::Value> {
        use std::process::Stdio;
        let output = tokio::process::Command::new(&self.command)
            .args(&self.args)
            .args(args)
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| {
                format!(
                    "failed to spawn Cube command: {} {}",
                    self.command.display(),
                    self.args.join(" ")
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            return Err(CubeCliError {
                host: "local".to_owned(),
                exit_code: output.status.code(),
                stderr,
                stdout,
            }
            .into());
        }
        serde_json::from_slice(&output.stdout).context("failed to decode Cube JSON output")
    }
}

#[async_trait]
impl CubeJsonTransport for LocalCube {
    async fn run_cube_json(&self, args: &[&str]) -> Result<serde_json::Value> {
        self.run_cube_json_within(args, Duration::from_secs(30)).await
    }

    async fn run_cube_json_within(&self, args: &[&str], budget: Duration) -> Result<serde_json::Value> {
        tokio::time::timeout(budget, self.run(args))
            .await
            .context("local Cube command timed out")?
    }
}

pub async fn goto_workspace<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    workspace: &Path,
    selector: &str,
    value: &str,
) -> Result<()> {
    transport
        .run_cube_json_within(
            &[
                "--json",
                "workspace",
                "goto",
                "--workspace",
                &workspace.display().to_string(),
                selector,
                value,
            ],
            crate::cube_op_budget::GOTO,
        )
        .await?;
    Ok(())
}

/// A failed `cube` CLI invocation that preserves the structured signals a
/// post-mortem needs — the process exit code and the captured
/// stderr/stdout — instead of collapsing them into an opaque string.
///
/// The SSH adapter returns this error on nonzero exit. Lease failure events
/// include its exit code and captured diagnostics, including setup failures
/// after a lease has already been granted.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CubeCliError {
    /// Host the cube command ran on (`"local"` or a remote host id).
    pub host: String,
    /// Cube's process exit code, or `None` when the process was killed by
    /// a signal / the transport could not determine one.
    pub exit_code: Option<i32>,
    /// Captured stderr (may be empty).
    pub stderr: String,
    /// Captured stdout (may be empty).
    pub stdout: String,
}

/// Non-open pull request state reported structurally by `cube workspace goto --pr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedPrState {
    Merged,
    Closed,
}

impl CubeCliError {
    /// Only cube's explicit structured refusal suppresses positioning retries.
    /// Older binaries, transport errors and malformed payloads remain retryable.
    pub fn positioning_refused(&self) -> bool {
        self.structured_envelope()
            .is_some_and(|value| value["error_kind"] == "workspace_positioning_refused" && value["retryable"] == false)
    }

    /// Non-open PR state carried on a structured positioning refusal (`"MERGED"`
    /// or `"CLOSED"`), or `None` when the refusal concerns an open PR or came
    /// from an envelope that omits `pr_state`.
    pub fn refused_non_open_pr_state(&self) -> Option<RefusedPrState> {
        if !self.positioning_refused() {
            return None;
        }
        match self.structured_envelope()?["pr_state"].as_str()? {
            "MERGED" => Some(RefusedPrState::Merged),
            "CLOSED" => Some(RefusedPrState::Closed),
            _ => None,
        }
    }

    /// Cube's retry classification.
    ///
    /// An explicit `retryable: false` (including a structured positioning
    /// refusal) is terminal. Missing classification is retryable so callers
    /// apply their bounded budget: Cube's PR-resolution and PR-head-fetch
    /// failures omit the field and exit 2, and older binaries, transport
    /// errors, and malformed payloads say nothing. Legacy maintenance exits
    /// (75) remain retryable.
    pub fn retryable(&self) -> bool {
        self.structured_envelope()
            .and_then(|value| value["retryable"].as_bool())
            .unwrap_or(true)
    }

    /// Cube's own refusal message (the envelope's `error` string), free of the
    /// JSON wrapper, for the blocked label and the attention body.
    pub fn refusal_message(&self) -> Option<String> {
        if !self.positioning_refused() {
            return None;
        }
        self.structured_envelope()?["error"].as_str().map(str::to_owned)
    }

    /// The error envelope, wherever it sits in the captured output. Cube
    /// prints other diagnostics (fetch retries, op-divergence recovery) to
    /// stderr before the envelope, so the whole stream is not one document:
    /// try each top-level `{` line, last first, and accept the first object
    /// that parses and carries a retry classification.
    fn structured_envelope(&self) -> Option<serde_json::Value> {
        [&self.stderr, &self.stdout].into_iter().find_map(|output| {
            let starts = output
                .match_indices('{')
                .map(|(index, _)| index)
                .filter(|&index| index == 0 || output.as_bytes()[index - 1] == b'\n');
            let starts: Vec<usize> = starts.collect();
            starts.into_iter().rev().find_map(|start| {
                let value = serde_json::Deserializer::from_str(&output[start..])
                    .into_iter::<serde_json::Value>()
                    .next()?
                    .ok()?;
                value["retryable"].is_boolean().then_some(value)
            })
        })
    }

    /// The single-line human detail: trimmed stderr, else trimmed stdout,
    /// else a synthetic exit-status clause. The SSH adapter uses the same
    /// detail in error messages and structured logs.
    pub fn detail(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.to_owned();
        }
        let stdout = self.stdout.trim();
        if !stdout.is_empty() {
            return stdout.to_owned();
        }
        match self.exit_code {
            Some(code) => format!("exit status {code}"),
            None => "exit status unknown (killed by signal?)".to_owned(),
        }
    }

    /// Trimmed stderr clipped to at most `max` bytes (on a char boundary)
    /// for embedding in a dispatch-event `details` object without bloating
    /// the JSONL when a remote step dumps a large trace.
    pub fn clipped_stderr(&self, max: usize) -> String {
        let stderr = self.stderr.trim();
        boss_engine_utils::string_clip::clip_to_bytes_with_suffix(stderr, max, "… (clipped)")
    }
}

#[cfg(test)]
mod positioning_error_tests {
    use super::CubeCliError;

    #[test]
    fn retryability_uses_the_envelope_on_either_stream() {
        for kind in [
            "maintenance_busy",
            "command_timed_out",
            "deadline_exceeded",
            "fetch_failed",
        ] {
            for stdout in [false, true] {
                let envelope =
                    serde_json::json!({"error_kind": kind, "retryable": true, "error": "try again"}).to_string();
                let output = format!("fetch diagnostic\n{envelope}\n");
                let error = CubeCliError {
                    host: "remote".into(),
                    exit_code: Some(1),
                    stderr: if stdout { String::new() } else { output.clone() },
                    stdout: if stdout { output } else { String::new() },
                };
                assert!(error.retryable());
                assert!(!error.positioning_refused());
            }
        }
        let error = CubeCliError {
            host: "local".into(),
            exit_code: Some(75),
            stderr: String::new(),
            stdout: String::new(),
        };
        assert!(error.retryable());
    }

    #[test]
    fn unclassified_exit_two_envelopes_are_retryable() {
        for payload in [
            r#"{"error":"failed to resolve PR 42 in owner/repo: gh: connection reset"}"#,
            r#"{"error":"PR 42's head abcdef0123456789abcdef0123456789abcdef01 is not in the shared jj store; fetching the head branch failed: network; fetching the base repository's pull ref failed: network"}"#,
        ] {
            let error = CubeCliError {
                host: "local".into(),
                exit_code: Some(2),
                stderr: payload.into(),
                stdout: String::new(),
            };
            assert!(error.retryable(), "{payload}");
            assert!(!error.positioning_refused(), "{payload}");
        }
        let refused = CubeCliError {
            host: "local".into(),
            exit_code: Some(2),
            stderr: concat!(
                r#"{"error":"PR 42 is MERGED","#,
                r#""error_kind":"workspace_positioning_refused","#,
                r#""retryable":false}"#
            )
            .into(),
            stdout: String::new(),
        };
        assert!(!refused.retryable());
        assert!(refused.positioning_refused());
    }

    #[test]
    fn only_structured_refusals_stop_retries_on_local_and_remote_hosts() {
        for host in ["local", "remote-host"] {
            for (payload, refused) in [
                (
                    r#"{"error_kind":"workspace_positioning_refused","retryable":false,"error":"arbitrary diagnostic"}"#,
                    true,
                ),
                (
                    r#"{"error_kind":"workspace_positioning_refused","retryable":true}"#,
                    false,
                ),
                (r#"{"error":"workspace_positioning_refused unpushed content"}"#, false),
                ("workspace_positioning_refused", false),
                (r#"{"retryable":false}"#, false),
                (
                    "warning: jj fetch retry 1/3\n{\n  \"error\": \"x\",\n  \"error_kind\": \"workspace_positioning_refused\",\n  \"retryable\": false\n}",
                    true,
                ),
            ] {
                for stderr in [true, false] {
                    let error = CubeCliError {
                        host: host.into(),
                        exit_code: Some(2),
                        stderr: if stderr { payload.into() } else { String::new() },
                        stdout: if stderr { String::new() } else { payload.into() },
                    };
                    assert_eq!(error.positioning_refused(), refused, "{error}");
                }
            }
        }
    }
}

#[cfg(test)]
mod refusal_message_tests {
    use super::CubeCliError;

    #[test]
    fn refusal_message_is_cubes_error_string_without_the_envelope() {
        let error = CubeCliError {
            host: "local".into(),
            exit_code: Some(2),
            stdout: String::new(),
            stderr: "warning: retrying fetch\n{\n  \"error\": \"PR 7 is MERGED\",\n  \"error_kind\": \"workspace_positioning_refused\",\n  \"retryable\": false\n}\n".into(),
        };
        assert_eq!(error.refusal_message().as_deref(), Some("PR 7 is MERGED"));
        let transient = CubeCliError {
            stderr: r#"{"error":"network","error_kind":"command_failed","retryable":true}"#.into(),
            ..error
        };
        assert_eq!(transient.refusal_message(), None);
    }

    #[test]
    fn refused_non_open_pr_state_reads_only_structured_pr_state() {
        use super::RefusedPrState;

        for (payload, expected) in [
            (
                r#"{"error":"PR 7 is MERGED","error_kind":"workspace_positioning_refused","retryable":false,"pr_state":"MERGED"}"#,
                Some(RefusedPrState::Merged),
            ),
            (
                r#"{"error":"PR 7 is CLOSED","error_kind":"workspace_positioning_refused","retryable":false,"pr_state":"CLOSED"}"#,
                Some(RefusedPrState::Closed),
            ),
            (
                r#"{"error":"PR 7 is MERGED","error_kind":"workspace_positioning_refused","retryable":false}"#,
                None,
            ),
            (
                r#"{"error":"PR 7 returned no head.ref","error_kind":"workspace_positioning_refused","retryable":false,"pr_state":"OPEN"}"#,
                None,
            ),
            (
                r#"{"error":"network","error_kind":"command_failed","retryable":true,"pr_state":"MERGED"}"#,
                None,
            ),
        ] {
            let error = CubeCliError {
                host: "local".into(),
                exit_code: Some(2),
                stderr: payload.into(),
                stdout: String::new(),
            };
            assert_eq!(error.refused_non_open_pr_state(), expected, "{payload}");
        }
    }
}

impl fmt::Display for CubeCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host == "local" {
            write!(f, "Cube command failed: {}", self.detail())
        } else {
            write!(f, "ssh cube command failed on host {}: {}", self.host, self.detail())
        }
    }
}

impl std::error::Error for CubeCliError {}

/// A transport capable of running a `cube` invocation that emits JSON on
/// stdout and returning the parsed value.
///
/// The local client runs `cube` as a child process; the SSH adapter runs it
/// on a remote host. Both decode stdout into a [`serde_json::Value`]; the
/// command helpers below own everything past that point.
#[async_trait]
pub trait CubeJsonTransport: Send + Sync {
    /// Run `cube <args>` and return its parsed JSON stdout.
    async fn run_cube_json(&self, args: &[&str]) -> Result<serde_json::Value>;

    /// Run `cube <args>` with an explicit wall-clock budget, for a
    /// provisioning-class operation whose cost is dominated by work on the
    /// machine cube runs on rather than by the call itself — `workspace
    /// lease` and `repo ensure` (see [`crate::cube_op_budget`]).
    ///
    /// The default delegates to transports with no internal timeout. Bounded
    /// transports, including LocalCube and SSH, override this method to honor
    /// the caller's operation budget instead of their generic command timeout.
    async fn run_cube_json_within(&self, args: &[&str], budget: Duration) -> Result<serde_json::Value> {
        let _ = budget;
        self.run_cube_json(args).await
    }
}

// --- Wire payload structs shared by both transports -------------------------
//
// These small wrappers mirror the envelope cube wraps each subcommand's
// JSON in. The leaf records deserialize straight into the public
// `Cube*`/`CubeWorkspaceStatus` handle types from `crate::types` (which
// derive `Deserialize` with field names/renames matching the wire shape),
// so there is no second copy of those field sets to keep in sync.

#[derive(Deserialize)]
struct RepoEnsurePayload {
    repo_id: String,
}

#[derive(Deserialize)]
struct LeasePayload {
    workspace: LeaseWorkspace,
    /// Cube's per-candidate health report. On an `--allow-dirty` reclaim it
    /// holds exactly one entry carrying `dirty_verified` — see
    /// [`lease_workspace`].
    #[serde(default)]
    health_check: Vec<LeaseHealthCheck>,
}

#[derive(Deserialize)]
struct LeaseWorkspace {
    lease_id: Option<String>,
    workspace_id: String,
    workspace_path: PathBuf,
}

#[derive(Deserialize)]
struct LeaseHealthCheck {
    /// Present only on the `--allow-dirty` reclaim path. `Some(false)` means
    /// cube handed the workspace over but its working copy held nothing left
    /// to recover.
    #[serde(default)]
    dirty_verified: Option<bool>,
}

#[derive(Deserialize)]
struct ChangePayload {
    change: ChangeRecord,
}

#[derive(Deserialize)]
struct ChangeRecord {
    change_id: String,
}

#[derive(Deserialize)]
struct StatusPayload {
    workspace: CubeWorkspaceStatus,
}

#[derive(Deserialize)]
struct ListWorkspacesPayload {
    workspaces: Vec<crate::types::RegisteredWorkspace>,
}

#[derive(Deserialize)]
struct ListReposPayload {
    repos: Vec<CubeRepoSummary>,
}

// --- Command helpers --------------------------------------------------------

/// Ensure cube knows about `origin`, cloning it on the first call for a
/// given machine.
///
/// Runs under [`crate::cube_op_budget::REPO_ENSURE`] rather than the
/// transport's generic bound: the first ensure for a repo performs a
/// `jj git clone`, which on a remote host that has never seen the repo is
/// the single most expensive cube call the dispatcher makes.
pub async fn ensure_repo<T: CubeJsonTransport + ?Sized>(transport: &T, origin: &str) -> Result<CubeRepoHandle> {
    let payload: RepoEnsurePayload = serde_json::from_value(
        transport
            .run_cube_json_within(
                &repo_ensure_args(origin),
                crate::cube_op_budget::repo_ensure_transport_budget(),
            )
            .await?,
    )
    .context("decoding `cube repo ensure` payload")?;
    Ok(CubeRepoHandle {
        repo_id: payload.repo_id,
    })
}

/// Lease a cube workspace.
///
/// When `allow_dirty` is set this is a *recovery* lease: cube reclaims the
/// named workspace without resetting it. Note that a successful
/// `--allow-dirty` lease does not establish that anything was recovered — a
/// workspace that had already been reset is handed over just as happily. The
/// returned [`CubeWorkspaceLease::dirty_verified`] is cube's verdict on
/// whether the working copy really still held work; `Some(false)` is the
/// signal to fall back to the engine's own recovery patch.
///
/// Runs under [`crate::cube_op_budget::LEASE`] rather than the transport's
/// generic bound. A lease is not a quick remote command: cube stacks a
/// health scan, a quarantine-reclaim scan and `jj workspace add` + setup
/// steps behind it, which is exactly why the dispatcher's bound for it is
/// 90s and not 30s.
pub async fn lease_workspace<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    repo_id: &str,
    task: &str,
    prefer_workspace_id: Option<&str>,
    allow_dirty: bool,
    exclude_workspace_ids: &[&str],
) -> Result<CubeWorkspaceLease> {
    // Cube releases the lease before reporting a setup failure. Otherwise the
    // caller receives an error without the lease identity needed for cleanup.
    let mut args: Vec<&str> = vec![
        "--json",
        "workspace",
        "lease",
        repo_id,
        "--task",
        task,
        "--release-on-setup-failure",
    ];
    if let Some(prefer) = prefer_workspace_id {
        args.extend_from_slice(&["--prefer", prefer]);
    }
    if allow_dirty {
        args.push("--allow-dirty");
    }
    for excluded in exclude_workspace_ids {
        args.extend_from_slice(&["--exclude", excluded]);
    }
    let payload: LeasePayload = serde_json::from_value(
        transport
            .run_cube_json_within(&args, crate::cube_op_budget::lease_transport_budget())
            .await?,
    )
    .context("decoding `cube workspace lease` payload")?;
    let lease_id = payload
        .workspace
        .lease_id
        .context("cube workspace lease response missing lease_id")?;
    // `dirty_verified` is cube's positive recovery check (see the flag docs
    // in `cube workspace lease --help`). It is reported only on the
    // `--allow-dirty` reclaim path; `None` elsewhere means "not applicable",
    // NOT "nothing recovered".
    let dirty_verified = payload.health_check.iter().find_map(|hc| hc.dirty_verified);
    Ok(CubeWorkspaceLease {
        lease_id,
        workspace_id: payload.workspace.workspace_id,
        workspace_path: payload.workspace.workspace_path,
        dirty_verified,
    })
}

pub async fn create_change<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    workspace_path: &Path,
    title: &str,
) -> Result<CubeChangeHandle> {
    let workspace_arg = workspace_path.display().to_string();
    let payload: ChangePayload = serde_json::from_value(
        transport
            .run_cube_json(&[
                "--json",
                "change",
                "create",
                "--workspace",
                workspace_arg.as_str(),
                "--title",
                title,
            ])
            .await?,
    )
    .context("decoding `cube change create` payload")?;
    Ok(CubeChangeHandle {
        change_id: payload.change.change_id,
    })
}

pub async fn release_workspace<T: CubeJsonTransport + ?Sized>(transport: &T, lease_id: &str) -> Result<()> {
    let _ = transport
        .run_cube_json(&["--json", "workspace", "release", "--lease", lease_id])
        .await?;
    Ok(())
}

/// End-of-run release: skip cube's dirty-preservation probe so the
/// workspace returns to the pool. Use it only after teardown preservation
/// succeeded; after a failed preservation use [`release_workspace`] so
/// cube's guard keeps or salvages a dirty tree.
pub async fn release_workspace_with_reset<T: CubeJsonTransport + ?Sized>(transport: &T, lease_id: &str) -> Result<()> {
    let _ = transport
        .run_cube_json(&["--json", "workspace", "release", "--lease", lease_id, "--force-reset"])
        .await?;
    Ok(())
}

pub async fn workspace_status<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    workspace_path: &Path,
) -> Result<CubeWorkspaceStatus> {
    let workspace_arg = workspace_path.display().to_string();
    let payload: StatusPayload = serde_json::from_value(
        transport
            .run_cube_json(&["--json", "workspace", "status", "--workspace", workspace_arg.as_str()])
            .await?,
    )
    .context("decoding `cube workspace status` payload")?;
    Ok(payload.workspace)
}

pub async fn heartbeat_lease<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    lease_id: &str,
    ttl_seconds: Option<u64>,
) -> Result<()> {
    let ttl_string = ttl_seconds.map(|ttl| ttl.to_string());
    let mut args: Vec<&str> = vec!["--json", "workspace", "heartbeat", "--lease", lease_id];
    if let Some(ttl) = ttl_string.as_deref() {
        args.extend_from_slice(&["--ttl-seconds", ttl]);
    }
    let _ = transport.run_cube_json(&args).await?;
    Ok(())
}

pub async fn force_release_lease<T: CubeJsonTransport + ?Sized>(
    transport: &T,
    lease_id: &str,
    reason: Option<&str>,
) -> Result<()> {
    let mut args: Vec<&str> = vec!["--json", "workspace", "force-release", "--lease", lease_id];
    if let Some(reason) = reason {
        args.extend_from_slice(&["--reason", reason]);
    }
    let _ = transport.run_cube_json(&args).await?;
    Ok(())
}

pub async fn list_workspaces<T: CubeJsonTransport + ?Sized>(transport: &T) -> Result<Vec<CubeWorkspaceStatus>> {
    Ok(registered_workspaces(transport)
        .await?
        .into_iter()
        .map(|row| row.status)
        .collect())
}

pub async fn registered_workspaces<T: CubeJsonTransport + ?Sized>(
    transport: &T,
) -> Result<Vec<crate::types::RegisteredWorkspace>> {
    let payload: ListWorkspacesPayload =
        serde_json::from_value(transport.run_cube_json(&["--json", "workspace", "list"]).await?)
            .context("decoding `cube workspace list` payload")?;
    Ok(payload.workspaces)
}

pub async fn list_repos<T: CubeJsonTransport + ?Sized>(transport: &T) -> Result<Vec<CubeRepoSummary>> {
    let payload: ListReposPayload = serde_json::from_value(transport.run_cube_json(&["--json", "repo", "list"]).await?)
        .context("decoding `cube repo list` payload")?;
    Ok(payload.repos)
}

/// Run `cube repo gc <repo_id>`: abandon the shared jj store's operations
/// older than cube's keep window and collect what nothing references.
///
/// Runs under [`crate::cube_op_budget::REPO_GC`]. A collection deletes one
/// file per abandoned operation and view and waits for an instant with no
/// `jj` process on the host, so it takes minutes, not the transport's
/// generic bound.
pub async fn gc_repo<T: CubeJsonTransport + ?Sized>(transport: &T, repo_id: &str) -> Result<()> {
    anyhow::ensure!(
        !repo_id.is_empty() && !repo_id.starts_with('-') && !repo_id.chars().any(char::is_whitespace),
        "invalid cube repo id {repo_id:?}"
    );
    transport
        .run_cube_json_within(
            &["--json", "repo", "gc", repo_id],
            crate::cube_op_budget::repo_gc_transport_budget(),
        )
        .await?;
    Ok(())
}

pub fn repo_ensure_args(repo_ref: &str) -> Vec<&str> {
    if git_utils::repo_slug::is_bare_repo_slug(repo_ref) {
        vec!["--json", "repo", "ensure", repo_ref.trim()]
    } else {
        vec!["--json", "repo", "ensure", "--origin", repo_ref]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[tokio::test]
    async fn local_failure_preserves_structured_diagnostics() {
        let cwd = tempfile::tempdir().unwrap();
        let cube = LocalCube {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "printf output; printf failure >&2; exit 7".into()],
            cwd: cwd.path().to_path_buf(),
            env: Vec::new(),
        };
        let error = cube.run(&[]).await.unwrap_err();
        let detail = error.downcast_ref::<CubeCliError>().unwrap();
        assert_eq!(detail.host, "local");
        assert_eq!(detail.exit_code, Some(7));
        assert_eq!(detail.stdout, "output");
        assert_eq!(detail.stderr, "failure");
        assert_eq!(error.to_string(), "Cube command failed: failure");
    }

    #[tokio::test]
    async fn local_cube_passes_its_environment_to_cube() {
        let cwd = tempfile::tempdir().unwrap();
        let cube = LocalCube {
            command: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf '{\"switch\":\"%s\"}' \"$CUBE_FETCH_COALESCING\"".into(),
            ],
            cwd: cwd.path().to_path_buf(),
            env: vec![("CUBE_FETCH_COALESCING".into(), "0".into())],
        };
        assert_eq!(cube.run(&[]).await.unwrap(), json!({"switch": "0"}));
    }

    // --- CubeCliError::detail() -------------------------------------------

    /// Build a `CubeCliError` from the three fields that drive `detail()` /
    /// `clipped_stderr()`; `host` is irrelevant to both so it's fixed.
    fn err(exit_code: Option<i32>, stderr: &str, stdout: &str) -> CubeCliError {
        CubeCliError {
            host: "test-host".to_owned(),
            exit_code,
            stderr: stderr.to_owned(),
            stdout: stdout.to_owned(),
        }
    }

    #[test]
    fn detail_prefers_trimmed_stderr_when_present() {
        // Non-empty stderr wins outright, and is trimmed.
        assert_eq!(
            err(Some(1), "  boom on stderr  \n", "ignored stdout").detail(),
            "boom on stderr"
        );
    }

    #[test]
    fn detail_falls_back_to_trimmed_stdout_when_stderr_blank() {
        // Whitespace-only stderr is treated as empty; trimmed stdout is used.
        assert_eq!(
            err(Some(2), "   \n\t", "  fallback on stdout \n").detail(),
            "fallback on stdout"
        );
    }

    #[test]
    fn detail_synthesizes_exit_status_with_code() {
        // Both streams blank → synthetic clause carrying the exit code.
        assert_eq!(err(Some(42), "", "   ").detail(), "exit status 42");
    }

    #[test]
    fn detail_synthesizes_unknown_status_when_signal_killed() {
        // Both streams blank and no code (killed by signal) → the documented
        // "unknown" clause rather than a bogus code.
        assert_eq!(err(None, "  ", "").detail(), "exit status unknown (killed by signal?)");
    }

    // --- CubeCliError::clipped_stderr() -----------------------------------

    #[test]
    fn clipped_stderr_returns_whole_trimmed_when_under_limit() {
        // Under the limit: the full trimmed stderr comes back with no marker.
        let e = err(Some(1), "  short trace  ", "");
        assert_eq!(e.clipped_stderr(64), "short trace");
    }

    #[test]
    fn clipped_stderr_returns_whole_trimmed_at_exactly_limit() {
        // Boundary: len == max is "under or equal", so still returned whole.
        let e = err(Some(1), "abcde", "");
        assert_eq!(e.clipped_stderr(5), "abcde");
    }

    #[test]
    fn clipped_stderr_clips_ascii_over_limit() {
        // Over the limit on ASCII: exactly `max` bytes kept, marker appended.
        let e = err(Some(1), "abcdefghij", "");
        assert_eq!(e.clipped_stderr(4), "abcd… (clipped)");
    }

    #[test]
    fn clipped_stderr_clips_on_char_boundary_without_splitting_codepoint() {
        // Each `€` is 3 bytes (boundaries at 0,3,6,9,12). max=4 lands mid the
        // second codepoint; the loop must back up to byte 3 so the slice is
        // valid UTF-8. If it didn't, slicing would panic.
        let e = err(Some(1), "€€€€", "");
        let clipped = e.clipped_stderr(4);
        assert_eq!(clipped, "€… (clipped)");
        // Prove we never split a codepoint: the kept prefix is whole chars.
        assert!(clipped.starts_with('€'));
    }

    #[test]
    fn clipped_stderr_can_back_up_to_empty_prefix() {
        // A single multibyte char with max below its first boundary backs the
        // end index all the way to 0 rather than panicking mid-codepoint.
        let e = err(Some(1), "€ padded so it exceeds the limit", "");
        let clipped = e.clipped_stderr(2);
        assert_eq!(clipped, "… (clipped)");
    }

    // --- Command helpers: argv construction + decode ----------------------

    /// A [`CubeJsonTransport`] that records the argv (and the budget, if
    /// any) of its single expected call and replays a canned JSON envelope.
    /// Tests assert the recorded argv and the decoded handle — observable
    /// behavior only.
    ///
    /// The explicit-budget override records the caller's requested timeout,
    /// while plain calls retain None.
    struct RecordingTransport {
        recorded: Mutex<Option<Vec<String>>>,
        budget: Mutex<Option<Duration>>,
        response: serde_json::Value,
    }

    impl RecordingTransport {
        fn new(response: serde_json::Value) -> Self {
            Self {
                recorded: Mutex::new(None),
                budget: Mutex::new(None),
                response,
            }
        }

        /// The argv captured from the (single) `run_cube_json` call.
        fn argv(&self) -> Vec<String> {
            self.recorded
                .lock()
                .unwrap()
                .clone()
                .expect("run_cube_json was never called")
        }

        /// The budget the helper requested, or `None` if it used the plain
        /// unbudgeted call.
        fn budget(&self) -> Option<Duration> {
            *self.budget.lock().unwrap()
        }
    }

    #[async_trait]
    impl CubeJsonTransport for RecordingTransport {
        async fn run_cube_json(&self, args: &[&str]) -> Result<serde_json::Value> {
            *self.recorded.lock().unwrap() = Some(args.iter().map(|s| s.to_string()).collect());
            Ok(self.response.clone())
        }

        async fn run_cube_json_within(&self, args: &[&str], budget: Duration) -> Result<serde_json::Value> {
            *self.budget.lock().unwrap() = Some(budget);
            self.run_cube_json(args).await
        }
    }

    // --- Per-operation budgets -------------------------------------------

    /// Provisioning helpers request their named budget from bounded transports.
    #[tokio::test]
    async fn lease_workspace_requests_the_lease_budget() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-1", "workspace_id": "ws-1", "workspace_path": "/tmp/ws-1" }
        }));
        lease_workspace(&t, "repo-1", "do a thing", None, false, &[])
            .await
            .unwrap();
        assert_eq!(t.budget(), Some(crate::cube_op_budget::lease_transport_budget()));
    }

    #[tokio::test]
    async fn goto_requests_the_positioning_budget() {
        let transport = RecordingTransport::new(json!({}));
        goto_workspace(&transport, Path::new("/tmp/workspace"), "--pr", "42")
            .await
            .unwrap();
        assert_eq!(transport.budget(), Some(crate::cube_op_budget::GOTO));
        assert_eq!(
            transport.argv(),
            [
                "--json",
                "workspace",
                "goto",
                "--workspace",
                "/tmp/workspace",
                "--pr",
                "42"
            ]
        );
    }

    /// `repo ensure` performs the first-time clone, so it gets its own
    /// budget for the same reason.
    #[tokio::test]
    async fn ensure_repo_requests_the_repo_ensure_budget() {
        let t = RecordingTransport::new(json!({ "repo_id": "repo-123" }));
        ensure_repo(&t, "bduff").await.unwrap();
        assert_eq!(t.budget(), Some(crate::cube_op_budget::repo_ensure_transport_budget()));
    }

    /// A store collection takes minutes, so it asks for its own budget, and a
    /// repo id can never be read as a flag.
    #[tokio::test]
    async fn gc_repo_requests_the_collection_budget_and_rejects_flag_like_ids() {
        let t = RecordingTransport::new(json!({ "store_gc": {} }));
        gc_repo(&t, "mono").await.unwrap();
        assert_eq!(t.budget(), Some(crate::cube_op_budget::repo_gc_transport_budget()));
        assert_eq!(t.argv(), ["--json", "repo", "gc", "mono"]);

        let rejected = RecordingTransport::new(json!({}));
        for id in ["", "--dry-run", "two words"] {
            assert!(gc_repo(&rejected, id).await.is_err(), "{id:?}");
        }
        assert_eq!(rejected.budget(), None, "nothing ran");
    }

    /// Cheap reads keep the transport default so unreachable hosts fail promptly.
    #[tokio::test]
    async fn cheap_reads_do_not_request_an_extended_budget() {
        let t = RecordingTransport::new(json!({
            "workspace": {
                "workspace_id": "ws-1",
                "workspace_path": "/tmp/ws-1",
                "state": "leased",
                "lease_id": "lease-1",
                "holder": "agent-019",
                "task": "chore",
                "leased_at_epoch_s": 100,
                "lease_expires_at_epoch_s": 200
            }
        }));
        workspace_status(&t, Path::new("/tmp/ws-1")).await.unwrap();
        assert_eq!(t.budget(), None);

        let t = RecordingTransport::new(json!({ "ok": true }));
        heartbeat_lease(&t, "lease-1", None).await.unwrap();
        assert_eq!(t.budget(), None);

        let t = RecordingTransport::new(json!({ "ok": true }));
        release_workspace(&t, "lease-1").await.unwrap();
        assert_eq!(t.budget(), None);
    }

    #[tokio::test]
    async fn ensure_repo_builds_argv_and_decodes_handle() {
        let t = RecordingTransport::new(json!({ "repo_id": "repo-123" }));
        let handle = ensure_repo(&t, "bduff").await.unwrap();
        // Bare slug routes through the positional `repo ensure <slug>` form.
        assert_eq!(t.argv(), ["--json", "repo", "ensure", "bduff"]);
        assert_eq!(
            handle,
            CubeRepoHandle {
                repo_id: "repo-123".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn lease_workspace_omits_optional_flags_by_default() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-1", "workspace_id": "ws-1", "workspace_path": "/tmp/ws-1" }
        }));
        let lease = lease_workspace(&t, "repo-1", "do a thing", None, false, &[])
            .await
            .unwrap();
        // No --prefer, no --allow-dirty, no --exclude; but always
        // --release-on-setup-failure.
        assert_eq!(
            t.argv(),
            [
                "--json",
                "workspace",
                "lease",
                "repo-1",
                "--task",
                "do a thing",
                "--release-on-setup-failure"
            ]
        );
        assert_eq!(
            lease,
            CubeWorkspaceLease {
                lease_id: "lease-1".to_owned(),
                workspace_id: "ws-1".to_owned(),
                workspace_path: PathBuf::from("/tmp/ws-1"),
                dirty_verified: None,
            }
        );
    }

    #[tokio::test]
    async fn lease_workspace_emits_all_optional_flags_when_supplied() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-2", "workspace_id": "ws-2", "workspace_path": "/tmp/ws-2" }
        }));
        lease_workspace(&t, "repo-1", "resume", Some("ws-pref"), true, &["old-a", "old-b"])
            .await
            .unwrap();
        // --prefer only when Some, --allow-dirty only when true, one
        // --exclude per excluded id, in that order.
        assert_eq!(
            t.argv(),
            [
                "--json",
                "workspace",
                "lease",
                "repo-1",
                "--task",
                "resume",
                "--release-on-setup-failure",
                "--prefer",
                "ws-pref",
                "--allow-dirty",
                "--exclude",
                "old-a",
                "--exclude",
                "old-b",
            ]
        );
    }

    /// The recovery lease decodes cube's `dirty_verified` verdict: `true`
    /// means cube handed back a working copy that still held unrecovered
    /// work, so no patch fallback is needed.
    #[tokio::test]
    async fn lease_workspace_decodes_dirty_verified_true() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-r", "workspace_id": "ws-r", "workspace_path": "/tmp/ws-r" },
            "health_check": [{ "workspace_id": "ws-r", "allow_dirty": true, "dirty_verified": true }],
        }));
        let lease = lease_workspace(&t, "repo-1", "resume", Some("ws-r"), true, &[])
            .await
            .unwrap();
        assert_eq!(lease.dirty_verified, Some(true));
    }

    /// `dirty_verified: false` is the whole point of the field: the lease
    /// succeeded, but cube recovered nothing and the caller must fall back to
    /// its own patch rather than assume a resumed tree.
    #[tokio::test]
    async fn lease_workspace_decodes_dirty_verified_false() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-r", "workspace_id": "ws-r", "workspace_path": "/tmp/ws-r" },
            "health_check": [{ "workspace_id": "ws-r", "allow_dirty": true, "dirty_verified": false }],
        }));
        let lease = lease_workspace(&t, "repo-1", "resume", Some("ws-r"), true, &[])
            .await
            .unwrap();
        assert_eq!(lease.dirty_verified, Some(false));
    }

    /// A normal (non-recovery) lease reports no verdict at all. `None` must
    /// stay distinguishable from `Some(false)`: "not applicable" is not
    /// "nothing recovered".
    #[tokio::test]
    async fn lease_workspace_reports_no_verdict_on_a_normal_lease() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-n", "workspace_id": "ws-n", "workspace_path": "/tmp/ws-n" },
            "health_check": [{ "workspace_id": "ws-n", "health": "clean", "skipped": false }],
        }));
        let lease = lease_workspace(&t, "repo-1", "task", None, false, &[]).await.unwrap();
        assert_eq!(lease.dirty_verified, None);
    }

    /// Cube versions that predate the field (or a payload without a health
    /// check at all) must decode cleanly rather than failing the lease.
    #[tokio::test]
    async fn lease_workspace_tolerates_a_payload_without_health_check() {
        let t = RecordingTransport::new(json!({
            "workspace": { "lease_id": "lease-o", "workspace_id": "ws-o", "workspace_path": "/tmp/ws-o" },
        }));
        let lease = lease_workspace(&t, "repo-1", "task", None, false, &[]).await.unwrap();
        assert_eq!(lease.dirty_verified, None);
    }

    #[tokio::test]
    async fn lease_workspace_surfaces_missing_lease_id() {
        // A valid envelope shape but no lease_id → the documented error.
        let t = RecordingTransport::new(json!({
            "workspace": { "workspace_id": "ws-3", "workspace_path": "/tmp/ws-3" }
        }));
        let err = lease_workspace(&t, "repo-1", "t", None, false, &[]).await.unwrap_err();
        assert!(err.to_string().contains("missing lease_id"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn create_change_builds_argv_and_decodes_handle() {
        let t = RecordingTransport::new(json!({ "change": { "change_id": "chg-9" } }));
        let handle = create_change(&t, Path::new("/tmp/ws-1"), "My title").await.unwrap();
        assert_eq!(
            t.argv(),
            [
                "--json",
                "change",
                "create",
                "--workspace",
                "/tmp/ws-1",
                "--title",
                "My title"
            ]
        );
        assert_eq!(
            handle,
            CubeChangeHandle {
                change_id: "chg-9".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn release_workspace_builds_argv() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        release_workspace(&t, "lease-7").await.unwrap();
        assert_eq!(t.argv(), ["--json", "workspace", "release", "--lease", "lease-7"]);
    }

    #[tokio::test]
    async fn release_workspace_with_reset_builds_argv() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        release_workspace_with_reset(&t, "lease-7").await.unwrap();
        assert_eq!(
            t.argv(),
            ["--json", "workspace", "release", "--lease", "lease-7", "--force-reset"]
        );
    }

    #[tokio::test]
    async fn workspace_status_builds_argv_and_decodes() {
        let t = RecordingTransport::new(json!({
            "workspace": {
                "workspace_id": "ws-1",
                "workspace_path": "/tmp/ws-1",
                "state": "leased",
                "lease_id": "lease-1",
                "holder": "agent-019",
                "task": "chore",
                "leased_at_epoch_s": 100,
                "lease_expires_at_epoch_s": 200
            }
        }));
        let status = workspace_status(&t, Path::new("/tmp/ws-1")).await.unwrap();
        assert_eq!(t.argv(), ["--json", "workspace", "status", "--workspace", "/tmp/ws-1"]);
        assert_eq!(status.workspace_id, "ws-1");
        assert_eq!(status.state, "leased");
        assert_eq!(status.lease_id.as_deref(), Some("lease-1"));
    }

    #[tokio::test]
    async fn heartbeat_lease_omits_ttl_when_absent() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        heartbeat_lease(&t, "lease-1", None).await.unwrap();
        assert_eq!(t.argv(), ["--json", "workspace", "heartbeat", "--lease", "lease-1"]);
    }

    #[tokio::test]
    async fn heartbeat_lease_emits_ttl_when_supplied() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        heartbeat_lease(&t, "lease-1", Some(90)).await.unwrap();
        assert_eq!(
            t.argv(),
            [
                "--json",
                "workspace",
                "heartbeat",
                "--lease",
                "lease-1",
                "--ttl-seconds",
                "90"
            ]
        );
    }

    #[tokio::test]
    async fn force_release_lease_omits_reason_when_absent() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        force_release_lease(&t, "lease-1", None).await.unwrap();
        assert_eq!(t.argv(), ["--json", "workspace", "force-release", "--lease", "lease-1"]);
    }

    #[tokio::test]
    async fn force_release_lease_emits_reason_when_supplied() {
        let t = RecordingTransport::new(json!({ "ok": true }));
        force_release_lease(&t, "lease-1", Some("stale holder")).await.unwrap();
        assert_eq!(
            t.argv(),
            [
                "--json",
                "workspace",
                "force-release",
                "--lease",
                "lease-1",
                "--reason",
                "stale holder"
            ]
        );
    }

    #[tokio::test]
    async fn list_workspaces_builds_argv_and_decodes() {
        let t = RecordingTransport::new(json!({
            "workspaces": [
                {
                    "workspace_id": "ws-1",
                    "workspace_path": "/tmp/ws-1",
                    "state": "free",
                    "lease_id": null,
                    "holder": null,
                    "task": null,
                    "leased_at_epoch_s": null,
                    "lease_expires_at_epoch_s": null
                }
            ]
        }));
        let workspaces = list_workspaces(&t).await.unwrap();
        assert_eq!(t.argv(), ["--json", "workspace", "list"]);
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].workspace_id, "ws-1");
        assert_eq!(workspaces[0].state, "free");
    }

    #[tokio::test]
    async fn list_repos_builds_argv_and_decodes() {
        let t = RecordingTransport::new(json!({
            "repos": [
                {
                    "repo": "repo-1",
                    "origin": "git@github.com:spinyfin/mono.git",
                    "main_branch": "main",
                    "workspace_root": "/tmp/roots",
                    "workspace_prefix": "mono-agent"
                }
            ]
        }));
        let repos = list_repos(&t).await.unwrap();
        assert_eq!(t.argv(), ["--json", "repo", "list"]);
        assert_eq!(repos.len(), 1);
        // `repo` renames to `repo_id`; `source` defaults to None when absent.
        assert_eq!(repos[0].repo_id, "repo-1");
        assert_eq!(repos[0].origin, "git@github.com:spinyfin/mono.git");
        assert_eq!(repos[0].source, None);
    }
}
