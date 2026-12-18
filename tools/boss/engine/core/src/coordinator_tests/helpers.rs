//! Shared fixtures for the remaining in-crate `coordinator` test modules
//! (`coordinator_recovery` and `coordinator_launch`). The canonical compiled
//! coordinator fixture for independent suites lives in
//! `boss_engine_test_support::coordinator`; this transitional copy stays only
//! while the remaining modules still compile inside `engine_lib_test` (which
//! cannot depend on `runtime_test_support` without linking two copies of the
//! runtime crate and serializing behind its metadata build). The `pub(super) use`
//! re-exports below let every test module pull the whole vocabulary in with
//! `use super::helpers::*;`.

#![allow(unused_imports)]

pub(super) use crate::coordinator::*;

// Items the coordinator module uses internally but does not re-export; the
// integration tests name them directly.
pub(super) use boss_engine_storage_values::Host;
pub(super) use boss_engine_storage_values::pool_policy::{
    AUTOMATION_WORKER_ID_PREFIX, PROGRESSION_WORKER_ID_PREFIX, REVIEW_WORKER_ID_PREFIX,
};
pub(super) use boss_event_bus::{Event, EventKind, TopicFilter};
pub(super) use boss_execution_contracts::{HostAdapter, HostAdapterProvider, LocalHostAdapterProvider};
pub(super) use boss_protocol::{ExecutionKind, PauseReason};
pub(super) use std::path::Path;
pub(super) use tokio::sync::Semaphore;

pub(super) use crate::dispatch_inflight::InflightDispatches;
pub(super) use crate::effort::PoolModelTier;
pub(super) use crate::host_adapter::LocalHostAdapter;

pub(super) use crate::test_support::*;
pub(super) use std::future::pending;
pub(super) use std::path::PathBuf;
pub(super) use std::sync::Arc;
pub(super) use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub(super) use std::time::Duration;

pub(super) use anyhow::{Result, anyhow};
pub(super) use async_trait::async_trait;
pub(super) use tempfile::tempdir;
pub(super) use tokio::sync::Mutex;
pub(super) use tokio::time::sleep;

pub(super) use boss_protocol::{CreateRunInput, EngineToAppError, ExecutionStatus};

pub(super) use crate::work::{
    AddDependencyInput, CreateChoreInput, CreateExecutionInput, CreateProductInput, CreateProjectInput,
    CreateTaskInput, DispatchClaimOutcome, FinishExecutionRunInput, RequestExecutionInput, TaskStatus, WorkDb,
    WorkExecution, WorkItem, WorkItemPatch,
};
pub(super) use boss_execution_contracts::{ExecutionRunner, RunAttention, RunOutcome, RunWaitState};

/// Coordinator fixtures that exercise a launch seed the local driver's
/// discovered capability explicitly. The production probe never fabricates
/// this row, but hermetic Bazel tests intentionally have no CLI on PATH.
pub(super) fn seed_local_claude_driver(db: &WorkDb) {
    crate::test_support::insert_host_capability(db, "local", "driver=claude", "auto");
}

/// Recorded args for each `lease_workspace` call:
/// `(repo_id, task, prefer_workspace_id, allow_dirty, exclude_workspace_ids)`.
pub(super) type LeaseCall = (String, String, Option<String>, bool, Vec<String>);

// `#[cfg(test)]` is redundant under this file's `#[cfg(test)] mod tests` parent,
// but checkleft's `rust/giant-structs` check parses each file in isolation and
// cannot see the ancestor `cfg(test)`; the marker tells it this is the test-only
// fixture it is meant to skip (the builder-pattern rule targets production types).
type CreateChangeHook = Arc<dyn Fn(&std::path::Path) + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct FakeCubeClient {
    pub(super) ensure_calls: Mutex<Vec<String>>,
    pub(super) lease_calls: Mutex<Vec<LeaseCall>>,
    pub(super) goto_calls: Mutex<Vec<(String, u64)>>,
    /// Recorded args for each `goto_workspace_revision` call:
    /// `(workspace_path, sha)`. Distinct from `goto_calls` so a test can
    /// assert a post-merge review batch member positions via `--revision`
    /// and never through the PR-head path (which hard-errors on a merged
    /// PR).
    pub(super) goto_revision_calls: Mutex<Vec<(String, String)>>,
    pub(super) create_calls: Mutex<Vec<(String, String)>>,
    pub(super) release_calls: Mutex<Vec<String>>,
    pub(super) active_leases: Mutex<Vec<CubeWorkspaceStatus>>,
    pub(super) status_calls: Mutex<Vec<PathBuf>>,
    pub(super) heartbeat_calls: Mutex<Vec<(String, Option<u64>)>>,
    pub(super) force_release_calls: Mutex<Vec<(String, Option<String>)>>,
    /// Counts how many times `list_repos` has been invoked. Tests
    /// for the cold-pool probe assert this equals 1 across two
    /// dispatches against the same URL (probe is engine-lifetime
    /// deduped).
    pub(super) list_repos_calls: Mutex<u32>,
    /// Snapshot returned by `list_repos`. Default is the empty
    /// slice — most tests don't exercise the cold-pool probe and
    /// the empty list short-circuits before any attention item is
    /// written.
    pub(super) repos: Mutex<Vec<CubeRepoSummary>>,
    /// Runs once the lease call is accepted, before it returns: models a
    /// concurrent change (e.g. a sibling going live) landing mid-dispatch.
    pub(super) on_lease: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(super) fail_ensure: bool,
    /// When set, `ensure_repo` for this origin blocks for
    /// [`Self::slow_ensure_delay`] before returning. Models one item
    /// burning a chunk of the `cube repo ensure` timeout budget
    /// ([`CUBE_REPO_ENSURE_TIMEOUT`], 60s in production) while the rest of
    /// the ready queue waits behind it.
    pub(super) slow_ensure_origin: Option<String>,
    pub(super) slow_ensure_delay: Duration,
    pub(super) fail_lease: bool,
    /// When `fail_lease` is set, the inner error text. Defaults to
    /// `"cube workspace lease failed"`.
    pub(super) fail_lease_inner: Option<String>,
    /// When `fail_lease` is set and this is `Some`, wrap `fail_lease_inner`
    /// as the inner cause under this outer context so tests can assert
    /// `{err:#}` persistence through `record_start_failure`.
    pub(super) fail_lease_context: Option<String>,
    /// Panic on the next `lease_workspace` call (once). Models a spawned
    /// dispatch task aborting while the row is `claimed`, so tests can
    /// assert the RAII guard reverts the row to `ready`.
    pub(super) panic_on_next_lease: AtomicBool,
    /// Model the anaplian failure-mode A: cube exits non-zero on a
    /// post-lease setup step, surfaced as a typed [`CubeCliError`]
    /// carrying the exit code + stderr (as the remote SSH adapter
    /// does). Lets a test assert those signals reach the dispatch
    /// event `details`.
    pub(super) fail_lease_with_cube_cli_error: bool,
    /// Simulate cube refusing a `--prefer` request because the
    /// preferred workspace is held: `lease_workspace` errors when
    /// `prefer_workspace_id` is `Some(_)`. Models the "prefer set,
    /// no fallback" path — the engine should fail fast rather than
    /// silently landing on a different workspace.
    pub(super) fail_lease_when_prefer_set: bool,
    /// Fail the first N lease calls (0-indexed), then succeed. Used
    /// to model a single bad workspace being skipped via `any_free`
    /// retry when `preferred_workspace_id=null`.
    pub(super) fail_first_n_leases: usize,
    /// As `fail_first_n_leases`, but each failure is a typed [`CubeCliError`]
    /// (an unreachable remote or fetch failure).
    pub(super) fail_first_n_cube_cli_leases: usize,
    pub(super) fail_create: bool,
    pub(super) fail_bookmark_create: bool,
    pub(super) real_bookmarks: bool,
    /// Exercise actual checkout positioning as well as recovery in scratch jj repos.
    pub(super) position_real_workspace: bool,
    pub(super) bookmark_calls: Mutex<Vec<String>>,
    /// The `inherited_base` each bookmark creation was handed, in call order.
    pub(super) bookmark_inherited_bases: Mutex<Vec<Option<String>>>,
    pub(super) fail_goto: bool,
    pub(super) positioning_refused: AtomicBool,
    pub(super) goto_cube_error: Option<String>,
    /// Exit code for [`Self::goto_cube_error`]. Cube's unclassified PR
    /// lookup and head-fetch failures exit 2; defaults to 1.
    pub(super) goto_cube_exit_code: Option<i32>,
    /// Fail the first N `goto_workspace` calls, then succeed.
    pub(super) fail_first_n_goto: usize,
    /// Fail the first N `release_workspace` calls, then succeed.
    pub(super) fail_first_n_releases: usize,
    /// Fail the first N execution-bookmark creations, then succeed.
    pub(super) fail_first_n_bookmark_creates: usize,
    /// Fail the first N `positioned_parent` captures, then succeed.
    pub(super) fail_first_n_positioned_parent: AtomicUsize,
    /// Runs after a successful `create_change`, before dispatch captures `@-`.
    pub(super) on_create_change: Option<CreateChangeHook>,
    pub(super) closed_pr: bool,
    pub(super) goto_reset_bookmark: Option<String>,
    /// Make `recovery_pr_base` fail, as for a non-GitHub origin or a deleted PR base.
    pub(super) fail_pr_base: AtomicBool,
    /// Base branch `recovery_pr_base` reports; defaults to `main`.
    pub(super) pr_base: Mutex<Option<String>>,
    pub(super) dirty_verified: Option<bool>,
    pub(super) recovery_status: Option<CubeWorkspaceStatus>,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) next_workspace_id: Mutex<Option<String>>,
    /// Ordered queue of workspace IDs to return from successive
    /// `lease_workspace` calls. When non-empty, dequeues from the
    /// front; when empty, falls through to `next_workspace_id` or the
    /// default "mono-agent-001". Used by livelock tests that need the
    /// first lease call to return an occupied workspace and subsequent
    /// calls to return a free one.
    pub(super) workspace_id_queue: Mutex<std::collections::VecDeque<String>>,
    /// Canned response for `list_workspaces` — lets a test model cube
    /// reporting a workspace still leased to a dead worker so the
    /// stale-lease reclaim path (issue #962) can be exercised.
    pub(super) list_workspaces_response: Mutex<Vec<CubeWorkspaceStatus>>,
    /// When true, `list_workspaces` fails so a recovery retry can observe a
    /// transient registry fault without losing occupancy-keep evidence.
    pub(super) list_workspaces_fail: AtomicBool,
    /// When set, `release_workspace` records its call and then parks on this
    /// gate until the test notifies it. Models the field condition behind the
    /// 2026-07-31 silent-abort incident: a `cube workspace release` that ran
    /// for minutes, holding the spawn-failure arm of `run_execution` open
    /// long enough for a cancel to land in the middle of it. A gate rather
    /// than a sleep so the window is deterministic instead of timing-tuned.
    pub(super) release_gate: Option<Arc<tokio::sync::Notify>>,
    /// When true, `lease_workspace` records the call then waits forever.
    /// Models a cube lease hung behind `repo gc`.
    pub(super) hang_lease: bool,
    /// When set, each `lease_workspace` call (counted in-flight) waits for
    /// a permit from this semaphore before proceeding, so a test releases
    /// leases one at a time.
    pub(super) lease_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// When true, `lease_workspace` fails with an error whose chain holds a
    /// `tokio` elapsed deadline — what a transport that bounds itself
    /// reports — rather than hanging until the outer timeout.
    pub(super) fail_lease_with_elapsed: bool,
    /// In-flight hung (or slow) lease calls. Tests for the per-repo bound
    /// read this to observe concurrency.
    pub(super) in_flight_leases: std::sync::atomic::AtomicUsize,
    /// High-water mark of [`Self::in_flight_leases`].
    pub(super) peak_in_flight_leases: std::sync::atomic::AtomicUsize,
    /// Signalled each time a hung lease call is entered.
    pub(super) lease_entered: Arc<tokio::sync::Notify>,
}

impl FakeCubeClient {
    pub(super) fn with_real_workspace(mut self, root: &std::path::Path) -> Self {
        boss_engine_test_git::jj::JjRepo::new(root);
        self.workspace_root = Some(root.to_path_buf());
        self.real_bookmarks = true;
        self.with_next_workspace_id("worker")
    }

    pub(super) fn with_next_workspace_id(self, id: impl Into<String>) -> Self {
        *self.next_workspace_id.try_lock().expect("uncontended") = Some(id.into());
        self
    }

    pub(super) fn with_workspace_id_queue(self, ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        *self.workspace_id_queue.try_lock().expect("uncontended") = ids.into_iter().map(|s| s.into()).collect();
        self
    }

    pub(super) fn with_recovery_repo(self) -> Self {
        self.with_repos(vec![
            CubeRepoSummary::builder()
                .repo_id("mono")
                .origin(crate::test_support::TEST_REPO_REMOTE_URL)
                .main_branch("main")
                .workspace_root(PathBuf::from("/tmp"))
                .workspace_prefix("test")
                .build(),
        ])
    }

    pub(super) fn with_repos(self, repos: Vec<CubeRepoSummary>) -> Self {
        *self.repos.try_lock().expect("uncontended") = repos;
        self
    }

    pub(super) fn with_list_workspaces(self, rows: Vec<CubeWorkspaceStatus>) -> Self {
        *self.list_workspaces_response.try_lock().expect("uncontended") = rows;
        self
    }
}

crate::stub_cube_client! { FakeCubeClient {
    async fn ensure_repo(&self, origin: &str) -> Result<CubeRepoHandle> {
        self.ensure_calls.lock().await.push(origin.to_owned());
        if self.slow_ensure_origin.as_deref() == Some(origin) {
            tokio::time::sleep(self.slow_ensure_delay).await;
        }
        if self.fail_ensure {
            return Err(anyhow!("cube repo ensure failed"));
        }
        Ok(CubeRepoHandle {
            repo_id: "mono".to_owned(),
        })
    }

    async fn lease_workspace(
        &self,
        repo_id: &str,
        task: &str,
        prefer_workspace_id: Option<&str>,
        allow_dirty: bool,
        exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        let mut calls = self.lease_calls.lock().await;
        let call_index = calls.len();
        calls.push((
            repo_id.to_owned(),
            task.to_owned(),
            prefer_workspace_id.map(str::to_owned),
            allow_dirty,
            exclude_workspace_ids.iter().map(|s| s.to_string()).collect(),
        ));
        drop(calls);
        if self.fail_lease_with_elapsed {
            let elapsed = tokio::time::timeout(Duration::ZERO, pending::<()>())
                .await
                .expect_err("a zero deadline over a pending future elapses");
            return Err(anyhow::Error::new(elapsed).context("ssh run timed out for host fake"));
        }
        if self.hang_lease || self.lease_gate.is_some() {
            struct InflightGuard<'a>(&'a std::sync::atomic::AtomicUsize);
            impl Drop for InflightGuard<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let n = self.in_flight_leases.fetch_add(1, Ordering::SeqCst) + 1;
            let _guard = InflightGuard(&self.in_flight_leases);
            self.peak_in_flight_leases.fetch_max(n, Ordering::SeqCst);
            self.lease_entered.notify_waiters();
            match &self.lease_gate {
                Some(gate) => gate.acquire().await.expect("lease gate open").forget(),
                None => pending::<()>().await,
            }
        }
        if self.panic_on_next_lease.swap(false, Ordering::SeqCst) {
            panic!("fake cube lease panicked (claimed-dispatch RAII test)");
        }
        if self.fail_lease_with_cube_cli_error {
            return Err(crate::cube_commands::CubeCliError {
                host: "anaplian".to_owned(),
                exit_code: Some(1),
                stderr: "setup step `copy-config-secrets` failed: cp: backend/config-secrets.toml: \
                         No such file or directory"
                    .to_owned(),
                stdout: String::new(),
            }
            .into());
        }
        if self.fail_lease {
            let err = anyhow!(
                "{}",
                self.fail_lease_inner
                    .as_deref()
                    .unwrap_or("cube workspace lease failed")
            );
            return Err(match &self.fail_lease_context {
                Some(context) => err.context(context.clone()),
                None => err,
            });
        }
        if self.fail_lease_when_prefer_set && prefer_workspace_id.is_some() {
            return Err(anyhow!(
                "cube workspace lease failed: preferred workspace held by another worker"
            ));
        }
        if call_index < self.fail_first_n_cube_cli_leases {
            return Err(crate::cube_commands::CubeCliError {
                host: "local".to_owned(),
                exit_code: Some(1),
                stderr: "fetch failed: network unreachable".to_owned(),
                stdout: String::new(),
            }
            .into());
        }
        if call_index < self.fail_first_n_leases {
            return Err(anyhow!("cube workspace lease failed: workspace has uncommitted work"));
        }
        if let Some(hook) = &self.on_lease {
            hook();
        }
        // Queue takes priority; falls through to next_workspace_id, then prefer,
        // then the default. The queue lets tests model a sequence of
        // workspace responses (e.g. occupied-then-free for livelock tests).
        let workspace_id = self
            .workspace_id_queue
            .lock()
            .await
            .pop_front()
            .or_else(|| self.next_workspace_id.try_lock().ok().and_then(|g| g.clone()))
            .or_else(|| prefer_workspace_id.map(str::to_owned))
            .unwrap_or_else(|| "mono-agent-001".to_owned());
        self.active_leases.lock().await.push(CubeWorkspaceStatus::builder()
            .workspace_id(workspace_id.clone())
            .workspace_path(self.workspace_root.clone().unwrap_or_else(|| PathBuf::from("/tmp")).join(&workspace_id))
            .state("leased").lease_id("lease-1").build());
        Ok(CubeWorkspaceLease {
            lease_id: "lease-1".to_owned(),
            workspace_id: workspace_id.clone(),
            workspace_path: self.workspace_root.clone().unwrap_or_else(|| PathBuf::from("/tmp")).join(&workspace_id),
            dirty_verified: if allow_dirty { self.dirty_verified } else { None },
        })
    }

    async fn create_change(&self, workspace_path: &std::path::Path, title: &str) -> Result<CubeChangeHandle> {
        self.create_calls
            .lock()
            .await
            .push((workspace_path.display().to_string(), title.to_owned()));
        if self.fail_create {
            return Err(anyhow!("cube change create failed"));
        }
        if self.position_real_workspace {
            boss_engine_test_git::jj::JjRepo::run(workspace_path, &["describe", "-m", title]);
        }
        if let Some(hook) = &self.on_create_change {
            hook(workspace_path);
        }
        Ok(CubeChangeHandle {
            change_id: "chg-1".to_owned(),
        })
    }

    async fn goto_workspace(&self, workspace_path: &std::path::Path, pr: u64) -> Result<()> {
        if let Some(stderr) = &self.goto_cube_error {
            return Err(crate::cube_commands::CubeCliError {
                host: "local".into(),
                exit_code: Some(self.goto_cube_exit_code.unwrap_or(1)),
                stderr: stderr.clone(),
                stdout: String::new(),
            }.into());
        }
        let call_index = {
            let mut calls = self.goto_calls.lock().await;
            calls.push((workspace_path.display().to_string(), pr));
            calls.len() - 1
        };
        if self.positioning_refused.load(Ordering::SeqCst) {
            return Err(boss_host_execution::cube::CubeCliError {
                host: "local".into(),
                exit_code: Some(2),
                stderr: serde_json::json!({
                    "error_kind": "workspace_positioning_refused",
                    "retryable": false,
                    "error": "Cannot position abc123 onto def456: unpublished content. Inspect the commits and resolve before launching."
                }).to_string(),
                stdout: String::new(),
            }.into());
        }
        if call_index < self.fail_first_n_goto {
            return Err(anyhow!("cube workspace goto failed"));
        }
        if self.closed_pr {
            return Err(anyhow!("unexpected goto of a closed PR"));
        }
        if self.fail_goto {
            return Err(anyhow!("cube workspace goto failed"));
        }
        if self.position_real_workspace {
            boss_engine_test_git::jj::JjRepo::run(workspace_path, &["new", &format!("pr/{pr}"), "-m", "PR checkout"]);
        }
        if let Some(bookmark) = &self.goto_reset_bookmark {
            boss_engine_test_git::jj::JjRepo::run(workspace_path, &["bookmark", "set", bookmark, "-r", &format!("pr/{pr}"), "--allow-backwards"]);
        }
        Ok(())
    }

    async fn goto_workspace_revision(&self, workspace_path: &std::path::Path, sha: &str) -> Result<()> {
        self.goto_revision_calls
            .lock()
            .await
            .push((workspace_path.display().to_string(), sha.to_owned()));
        if self.fail_goto {
            return Err(anyhow!("cube workspace goto --revision failed"));
        }
        if self.position_real_workspace {
            boss_engine_test_git::jj::JjRepo::run(workspace_path, &["new", sha, "-m", "Captured head checkout"]);
        }
        Ok(())
    }

    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        // Record BEFORE parking on the gate, so a test can observe that the
        // release was entered and still hold it open.
        let call_index = {
            let mut calls = self.release_calls.lock().await;
            calls.push(lease_id.to_owned());
            calls.len() - 1
        };
        if call_index < self.fail_first_n_releases {
            return Err(anyhow!("cube workspace release failed"));
        }
        self.active_leases.lock().await.retain(|ws| ws.lease_id.as_deref() != Some(lease_id));
        if let Some(gate) = self.release_gate.as_ref() {
            gate.notified().await;
        }
        Ok(())
    }

    async fn workspace_status(&self, workspace_path: &std::path::Path) -> Result<CubeWorkspaceStatus> {
        self.status_calls.lock().await.push(workspace_path.to_path_buf());
        if let Some(status) = &self.recovery_status {
            return Ok(status.clone());
        }
        Ok(CubeWorkspaceStatus::builder()
            .workspace_id("mono-agent-001")
            .workspace_path(workspace_path.to_path_buf())
            .state("leased")
            .lease_id("lease-1")
            .holder("boss/0")
            .task("test task")
            .leased_at_epoch_s(1_700_000_000)
            .lease_expires_at_epoch_s(1_700_001_800)
            .build())
    }

    async fn heartbeat_lease(&self, lease_id: &str, ttl_seconds: Option<u64>) -> Result<()> {
        self.heartbeat_calls
            .lock()
            .await
            .push((lease_id.to_owned(), ttl_seconds));
        Ok(())
    }

    async fn force_release_lease(&self, lease_id: &str, reason: Option<&str>) -> Result<()> {
        self.active_leases.lock().await.retain(|ws| ws.lease_id.as_deref() != Some(lease_id));
        self.force_release_calls
            .lock()
            .await
            .push((lease_id.to_owned(), reason.map(str::to_owned)));
        Ok(())
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        if self.list_workspaces_fail.load(Ordering::SeqCst) {
            anyhow::bail!("cube registry unavailable");
        }
        let mut rows = self.list_workspaces_response.lock().await.clone();
        rows.extend(self.active_leases.lock().await.clone());
        Ok(rows)
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        *self.list_repos_calls.lock().await += 1;
        let repos = self.repos.lock().await.clone();
        if repos.is_empty() && self.real_bookmarks {
            return Ok(vec![CubeRepoSummary::builder()
                .repo_id("mono")
                .origin(crate::test_support::TEST_REPO_REMOTE_URL)
                .main_branch("main")
                .workspace_root(self.workspace_root.clone().unwrap())
                .workspace_prefix("test")
                .build()]);
        }
        Ok(repos)
    }
    async fn recovery_pr_base(&self, _origin: &str, _pr: u64) -> Result<String> {
        if self.closed_pr {
            return Err(crate::host_adapter::closed_recovery_pr_error());
        }
        if self.fail_pr_base.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(boss_engine_recovery::execution_bookmark::base_unresolvable_error("PR base unavailable"));
        }
        Ok(self.pr_base.lock().await.clone().unwrap_or_else(|| "main".into()))
    }
    async fn create_execution_bookmark(&self, workspace: &std::path::Path, execution_id: &str, predecessor: Option<&boss_engine_recovery::execution_bookmark::ExecutionBookmark>, inherited_base: Option<&str>) -> Result<boss_engine_recovery::execution_bookmark::ExecutionBookmark> {
        let call_index = {
            let mut calls = self.bookmark_calls.lock().await;
            calls.push(execution_id.to_owned());
            calls.len() - 1
        };
        self.bookmark_inherited_bases.lock().await.push(inherited_base.map(str::to_owned));
        if self.fail_bookmark_create || call_index < self.fail_first_n_bookmark_creates { return Err(anyhow!("jj bookmark create failed")); }
        if self.real_bookmarks {
            return boss_engine_recovery::execution_bookmark::create_from(
                &boss_engine_recovery::execution_bookmark::LocalJj, workspace, execution_id, "local", predecessor, inherited_base
            ).await;
        }
        Ok(boss_engine_recovery::execution_bookmark::ExecutionBookmark {
            execution_id: execution_id.to_owned(), repo_path: workspace.to_path_buf(), host_id: "local".to_owned(), base_commit: None, pr_head_before: None
        })
    }
    async fn positioned_parent(&self, workspace: &std::path::Path) -> Result<String> {
        if self
            .fail_first_n_positioned_parent
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n: usize| n.checked_sub(1))
            .is_ok()
        {
            return Err(anyhow!("could not capture the positioned commit"));
        }
        if self.real_bookmarks || self.position_real_workspace {
            return boss_engine_recovery::execution_bookmark::one_commit(
                &boss_engine_recovery::execution_bookmark::LocalJj,
                workspace,
                "@-",
            )
            .await;
        }
        Ok("test-positioned-parent".into())
    }
} }

/// Recorded args for each `run` call:
/// `(worker_id, execution_id, workspace_path, cube_change_id)`.
pub(super) type RunnerCall = (String, String, String, Option<String>);

// See the note on `FakeCubeClient` above: the redundant `#[cfg(test)]` is what
// lets checkleft's per-file `rust/giant-structs` parser recognize this fixture
// as test-only and skip the builder-pattern requirement.
#[cfg(test)]
pub(super) struct FakeExecutionRunner {
    pub(super) calls: Mutex<Vec<RunnerCall>>,
    pub(super) fail: bool,
    pub(super) record_admission_on_failure: bool,
    /// When `fail` is set, the error text `run_execution` returns.
    /// Defaults to `"worker prompt failed"` so existing spawn-failure
    /// tests keep their original message.
    pub(super) fail_message: Option<String>,
    /// When `fail` is set and this is `Some`, wrap `fail_message` as the
    /// inner cause under this outer context (`anyhow!(msg).context(ctx)`),
    /// so tests can assert `{err:#}` persistence of the cause chain.
    pub(super) fail_context: Option<String>,
    /// Typed spawn-confirmation cause. When set, `run_execution` returns
    /// this error (so the coordinator can downcast it) instead of a
    /// string-only `fail_message`.
    pub(super) fail_source: Option<crate::runner::spawn_confirmation::SpawnConfirmationError>,
    /// When `true`, `run_execution` fails with a typed
    /// `BlockingDialogOnScreen` so the coordinator's spawn-failure arm
    /// can downcast it the same way a real pane-spawn refusal does.
    pub(super) fail_blocking_dialog: bool,
    pub(super) fail_credentials: bool,
    pub(super) credential_driver: &'static str,
    /// Fail this many `run_execution` calls (with `fail_message`), then
    /// behave as otherwise configured. Unlike the all-or-nothing `fail`, this lets one
    /// runner model a spawn path that is broken and then recovers — the
    /// shape a pre-start failure streak and its resolving success take.
    pub(super) fail_remaining: std::sync::atomic::AtomicUsize,
    /// When `true`, `run_execution` fails with a `SlotBusy` viewer
    /// rejection (wrapped the same way `spawn_flow` wraps it) instead
    /// of the generic `fail` error, so tests can exercise the
    /// hold-slot / requeue-instead-of-fail path distinctly from a
    /// genuine spawn failure. Takes priority over `fail`.
    pub(super) slot_busy: bool,
    pub(super) viewer_abort_failed: bool,
    /// When `Some`, the runner fails the way the codex-driver outage of
    /// 2026-08-06/07 did: a real
    /// [`StartWorkerError::ProgressIngress`] carrying the precondition text
    /// the ingress preparer rejected, wrapped in the same
    /// `spawning worker pane for run <id>` context `pane_spawn.rs` applies.
    /// Reproducing the concrete error type (rather than a bare `anyhow!`)
    /// is what exercises the classification the dispatch event, the
    /// attention body, and `bossctl dispatch diagnose` all read. Takes
    /// priority over `fail`.
    pub(super) progress_ingress_failure: Option<String>,
    pub(super) pending: bool,
    /// If `Some`, the runner reports this slot id back to the
    /// coordinator in the `RunOutcome`, simulating a successful
    /// tmux worker spawn. Used to verify that the
    /// coordinator stamps the slot-based agent_id onto the run
    /// record.
    pub(super) slot_id: Option<u8>,
    /// Resolved spawn knobs the fake runner reports back. `None`
    /// matches the default fake-runner contract (no effort/model
    /// resolution happened). Production `PaneSpawnRunner` always
    /// fills this in — tests that want to assert on the
    /// dispatcher's effort/model surfacing set it explicitly.
    pub(super) spawn_config: Option<crate::effort::SpawnConfig>,
    /// When `true`, simulate a mid-spawn cancel: cancel the
    /// execution row (via `work_db`, mirroring the real cancel path
    /// that ran while the spawn was in flight) and report
    /// `RunWaitState::CancelledDuringSpawn`. The coordinator must
    /// then release the deferred lease and skip completion recording.
    pub(super) cancelled_during_spawn: bool,
    /// Handle used by the `cancelled_during_spawn` path to cancel the
    /// row before returning. `None` for the default fake.
    pub(super) work_db: Option<Arc<WorkDb>>,
    /// Overrides the default outcome's `wait_state` (`WaitingHuman`).
    /// Used by teardown-wiring tests that need a `Terminal` /
    /// `WaitingDependency` outcome to drive the coordinator down the
    /// workspace-release path.
    pub(super) wait_state: Option<RunWaitState>,
    /// Fail spawn with a typed launch-time provider wait.
    pub(super) fail_driver_wait: bool,
}

impl Default for FakeExecutionRunner {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail: false,
            record_admission_on_failure: false,
            fail_message: None,
            fail_context: None,
            fail_source: None,
            fail_blocking_dialog: false,
            fail_credentials: false,
            credential_driver: "claude",
            fail_remaining: std::sync::atomic::AtomicUsize::new(0),
            slot_busy: false,
            viewer_abort_failed: false,
            progress_ingress_failure: None,
            pending: false,
            slot_id: None,
            spawn_config: None,
            cancelled_during_spawn: false,
            work_db: None,
            wait_state: None,
            fail_driver_wait: false,
        }
    }
}

#[async_trait]
impl ExecutionRunner for FakeExecutionRunner {
    async fn run_execution(
        &self,
        worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &std::path::Path,
        cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        self.calls.lock().await.push((
            worker_id.to_owned(),
            execution.id.clone(),
            workspace_path.display().to_string(),
            cube_change_id.map(str::to_owned),
        ));
        if self.pending {
            pending::<()>().await;
        }
        // The failure budget is spent before any other configured outcome,
        // so a runner can model "one genuine failure, then <whatever else
        // this runner does>" — including `slot_busy`.
        let fail_this_call = self
            .fail_remaining
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok();
        if fail_this_call {
            return Err(anyhow!(
                "{}",
                self.fail_message.as_deref().unwrap_or("worker prompt failed")
            ));
        }
        if self.viewer_abort_failed {
            // A rejected viewer can leave behind a worker whose identity was
            // recorded while the execution was still running.
            let db = self.work_db.as_ref().expect("viewer abort fixture requires a database");
            assert!(
                db.record_tmux_spawn_intent_for_execution(&execution.id, "boss", "boss-unreaped", "tok-unreaped",)
                    .unwrap()
            );
            return Err(
                anyhow::Error::new(crate::spawn_flow::StartWorkerError::ViewerAbortFailed {
                    error: EngineToAppError::SlotBusy {
                        occupying_run_id: Some("live-occupant".into()),
                    },
                    reason: "injected tmux teardown failure".into(),
                })
                .context("spawning worker pane"),
            );
        }
        if self.slot_busy {
            let root = EngineToAppError::SlotBusy {
                occupying_run_id: Some("exec_other_occupant".to_owned()),
            };
            return Err(anyhow::Error::new(root).context("failed to spawn worker pane"));
        }
        if let Some(source) = self.fail_source.clone() {
            return Err(anyhow::Error::from(source));
        }
        if self.fail_credentials {
            return Err(anyhow::Error::new(crate::driver::DriverCredentialsUnavailable::new(
                self.credential_driver,
                "CLI requested sign-in",
            ))
            .context("provisioning worker home"));
        }
        if self.fail_blocking_dialog {
            return Err(anyhow::Error::new(boss_tmux::BlockingDialogOnScreen {
                marker: "Do you want to proceed?".into(),
            })
            .context("spawn confirmation failed"));
        }
        if let Some(detail) = &self.progress_ingress_failure {
            let root = crate::spawn_flow::StartWorkerError::ProgressIngress(detail.clone());
            return Err(anyhow::Error::new(root).context(format!("spawning worker pane for run {}", execution.id)));
        }
        if self.fail_driver_wait {
            return Err(anyhow::Error::new(
                boss_work_db::DriverAllocationWait::builder()
                    .drivers(vec!["claude".to_owned()])
                    .until_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs() + 3600)
                    .build(),
            ));
        }
        if self.fail {
            if self.record_admission_on_failure {
                self.work_db
                    .as_ref()
                    .unwrap()
                    .record_driver_cli_admission("claude", Some("launch-time refusal awaiting recheck"))?;
            }
            let err = anyhow!("{}", self.fail_message.as_deref().unwrap_or("worker prompt failed"));
            return Err(match &self.fail_context {
                Some(context) => err.context(context.clone()),
                None => err,
            });
        }

        if self.cancelled_during_spawn {
            // Mirror the real race: the cancel landed while the
            // spawn round-trip was in flight, marking the row
            // cancelled. The runner (having reaped the pane) reports
            // CancelledDuringSpawn so the coordinator releases the
            // lease the cancel path left held.
            if let Some(db) = &self.work_db {
                db.cancel_running_execution(&execution.id)
                    .expect("cancel row in fake mid-spawn cancel");
            }
            return Ok(RunOutcome {
                wait_state: RunWaitState::CancelledDuringSpawn,
                result_summary: Some("cancelled during spawn".to_owned()),
                attention: None,
                slot_id: None,
                spawn_config: None,
            });
        }

        Ok(RunOutcome {
            wait_state: self.wait_state.unwrap_or(RunWaitState::WorkerPaneAlive),
            result_summary: Some(format!("finished {}", execution.kind)),
            attention: Some(RunAttention {
                kind: "worker_escalation".to_owned(),
                title: format!("Review {}", execution.kind),
                body_markdown: format!("Review {}", test_work_item_name(work_item)),
            }),
            slot_id: self.slot_id,
            spawn_config: self.spawn_config.clone(),
        })
    }
}

pub(super) async fn wait_for_execution_status(db: &WorkDb, execution_id: &str, expected: ExecutionStatus) {
    // Dispatch fixtures with real recovery pointers execute several jj
    // subprocesses before the terminal transition can be observed.
    for _ in 0..3000 {
        let execution = db.get_execution(execution_id).unwrap();
        if execution.status == expected {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("execution {execution_id} never reached status `{expected}`");
}

pub(super) fn test_work_item_name(work_item: &WorkItem) -> &str {
    match work_item {
        WorkItem::Product(product) => &product.name,
        WorkItem::Project(project) => &project.name,
        WorkItem::Task(task) | WorkItem::Chore(task) => &task.name,
    }
}

/// Helper: create a product + chore pair and return their ids. When
/// `pr_url` is `Some`, the chore's `pr_url` field is also set so that
/// `schedule_execution` picks it up for the reviewer positioning path.
pub(super) fn make_pr_review_fixture(db: &WorkDb, pr_url: Option<&str>) -> (String, String) {
    let product = create_test_product_named(db, "TestProduct");
    let chore = create_test_chore(db, product.id.clone(), "Test chore");
    if let Some(url) = pr_url {
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                pr_url: Some(url.to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    }
    (product.id, chore.id)
}
