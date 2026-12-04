//! Progress for the engine-owned terminal preparation; the shell starts only after it succeeds.
use super::handler_helpers::get_pr_head_branch;
use super::*;
use std::time::Instant;

pub(super) struct TerminalPreparation {
    sink: Arc<SessionSink>,
    request_id: String,
    work_item_id: String,
    started: Instant,
}

impl TerminalPreparation {
    pub(super) fn new(sink: Arc<SessionSink>, request_id: String, work_item_id: String) -> Self {
        tracing::info!(%request_id, %work_item_id, "terminal open requested");
        Self {
            sink,
            request_id,
            work_item_id,
            started: Instant::now(),
        }
    }

    pub(super) async fn run<T>(
        &self,
        step: &str,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let started = Instant::now();
        self.report(step, "started", 0, None);
        let result = operation.await.with_context(|| format!("{step} failed"));
        let error = result.as_ref().err().map(|err| format!("{err:#}"));
        self.report(
            step,
            if error.is_some() { "failed" } else { "completed" },
            started.elapsed().as_millis() as u64,
            error,
        );
        result
    }

    fn report(&self, step: &str, status: &str, elapsed_ms: u64, error: Option<String>) {
        tracing::info!(request_id = %self.request_id, work_item_id = %self.work_item_id,
            step, status, elapsed_ms, total_elapsed_ms = self.started.elapsed().as_millis() as u64,
            error = ?error, "terminal preparation");
        send_response(
            &self.sink,
            &self.request_id,
            FrontendEvent::ReviewTerminalProgress {
                work_item_id: self.work_item_id.clone(),
                step: step.to_owned(),
                status: status.to_owned(),
                elapsed_ms,
                error,
            },
        );
    }
}

/// Run a `jj` subcommand in `dir` with the standard stdio / kill-on-drop
/// envelope and map its outcome to a `Result<()>`. `display` is a
/// human-readable rendering of the command reused in both the
/// spawn-failure and non-zero-exit error messages. Callers feed the
/// returned error through `fail_with_release!`.
async fn run_jj(dir: &std::path::Path, args: &[&str], display: &str) -> Result<()> {
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        TokioCommand::new("jj")
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("workspace command timed out after 120 seconds")?
    .map_err(|e| anyhow::anyhow!("failed to spawn {display}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{display} failed: {}", stderr.trim());
    }
    Ok(())
}

/// Orchestrate the review-terminal workspace setup for
/// [`FrontendRequest::OpenReviewTerminal`].
///
/// 1. Ensure the repo is registered with cube.
/// 2. Lease a workspace for that repo.
/// 3. Resolve the PR head branch via `gh pr view`.
/// 4. Fetch remote state with `jj git fetch`.
/// 5. Create a new jj commit atop `<branch>@origin` with `jj new`.
/// 6. Return `(workspace_path, lease_id)` to the caller.
///
/// On any failure after a lease is acquired, the lease is released
/// before returning the error so we don't leak idle workspaces.
pub(super) async fn open_review_terminal_async(
    cube_client: &Arc<dyn CubeClient>,
    repo_remote_url: &str,
    pr_url: &str,
    work_item_id: &str,
    progress: &TerminalPreparation,
) -> Result<(String, String)> {
    // Step 1: ensure repo
    let repo = progress
        .run("Registering repository", cube_client.ensure_repo(repo_remote_url))
        .await
        .with_context(|| format!("cube repo ensure failed for {repo_remote_url}"))?;

    // Step 2: lease workspace
    let task_label = format!("review terminal for {work_item_id}");
    let lease = progress
        .run(
            "Leasing workspace",
            cube_client.lease_workspace(&repo.repo_id, &task_label, None, false, &[]),
        )
        .await
        .with_context(|| format!("cube workspace lease failed for repo {}", repo.repo_id))?;

    // Helper: release lease and propagate the original error.
    macro_rules! fail_with_release {
        ($err:expr) => {{
            let e = $err;
            if let Err(cleanup) = cube_client.release_workspace(&lease.lease_id).await {
                tracing::warn!(request_id = %progress.request_id, work_item_id, error = %cleanup, "terminal workspace release failed");
            }
            return Err(e);
        }};
    }

    // Step 3: resolve PR head branch
    let head_branch = match progress
        .run("Resolving PR head", async {
            tokio::time::timeout(std::time::Duration::from_secs(120), get_pr_head_branch(pr_url))
                .await
                .context("PR head lookup timed out after 120 seconds")?
        })
        .await
    {
        Ok(b) => b,
        Err(e) => fail_with_release!(e),
    };

    // Step 4: jj git fetch
    if let Err(e) = progress
        .run(
            "Fetching repository (including waiting for the repository lock)",
            run_jj(&lease.workspace_path, &["git", "fetch"], "jj git fetch"),
        )
        .await
    {
        fail_with_release!(e);
    }

    // Step 5: jj new <branch>@origin
    let rev = format!("{head_branch}@origin");
    if let Err(e) = progress
        .run(
            "Positioning workspace on PR head",
            run_jj(&lease.workspace_path, &["new", &rev], &format!("jj new {rev}")),
        )
        .await
    {
        fail_with_release!(e);
    }

    Ok((lease.workspace_path.display().to_string(), lease.lease_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_is_ordered_and_failure_names_the_step() {
        let (shutdown, _receiver) = tokio::sync::oneshot::channel();
        let sink = Arc::new(SessionSink::new(shutdown, Arc::new(boss_metrics::Registry::default())));
        let progress = TerminalPreparation::new(sink.clone(), "request-a".into(), "task-a".into());
        progress.run("Leasing workspace", async { Ok(()) }).await.unwrap();
        let error = progress
            .run("Fetching repository", async {
                Err::<(), _>(anyhow::anyhow!("fetch unavailable"))
            })
            .await;
        assert!(format!("{:#}", error.unwrap_err()).contains("Fetching repository failed"));
        for (expected_step, expected_status) in [
            ("Leasing workspace", "started"),
            ("Leasing workspace", "completed"),
            ("Fetching repository", "started"),
            ("Fetching repository", "failed"),
        ] {
            let event = sink.next().await.unwrap();
            assert_eq!(event.request_id.as_deref(), Some("request-a"));
            let FrontendEvent::ReviewTerminalProgress {
                work_item_id,
                step,
                status,
                error,
                ..
            } = event.payload
            else {
                panic!("expected terminal progress");
            };
            assert_eq!(work_item_id, "task-a");
            assert_eq!(step, expected_step);
            assert_eq!(status, expected_status);
            assert_eq!(error.is_some(), status == "failed");
            if let Some(error) = error {
                assert!(error.contains("fetch unavailable"));
            }
        }
    }
}
