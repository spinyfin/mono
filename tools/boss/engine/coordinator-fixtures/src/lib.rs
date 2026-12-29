//! Runtime-independent coordinator test fixtures: the fake cube client and the
//! work-db helpers shared by every coordinator test suite.
//!
//! This crate depends only on contract, host, recovery and work-db crates, so
//! both `engine_lib_test` and the independent suites in
//! `engine-test-support` can link the same compiled copy without pulling a
//! second copy of the runtime crate into their graph.

use std::future::pending;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};
use boss_protocol::ExecutionStatus;
use boss_work_db::test_support::{create_test_chore, create_test_product_named, insert_host_capability};
use boss_work_db::{WorkDb, WorkItem, WorkItemPatch};
use tokio::sync::Mutex;
use tokio::time::sleep;

/// Coordinator fixtures that exercise a launch seed the local driver's
/// discovered capability explicitly. The production probe never fabricates
/// this row, but hermetic Bazel tests intentionally have no CLI on PATH.
pub fn seed_local_claude_driver(db: &WorkDb) {
    insert_host_capability(db, "local", "driver=claude", "auto");
}

/// Recorded args for each `lease_workspace` call:
/// `(repo_id, task, prefer_workspace_id, allow_dirty, exclude_workspace_ids)`.
pub type LeaseCall = (String, String, Option<String>, bool, Vec<String>);

pub type CreateChangeHook = Arc<dyn Fn(&std::path::Path) + Send + Sync>;
pub type LeaseHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default, bon::Builder)]
pub struct FakeCubeClient {
    #[builder(default)]
    pub ensure_calls: Mutex<Vec<String>>,
    #[builder(default)]
    pub lease_calls: Mutex<Vec<LeaseCall>>,
    #[builder(default)]
    pub goto_calls: Mutex<Vec<(String, u64)>>,
    /// Recorded args for each `goto_workspace_revision` call:
    /// `(workspace_path, sha)`. Distinct from `goto_calls` so a test can
    /// assert a post-merge review batch member positions via `--revision`
    /// and never through the PR-head path (which hard-errors on a merged
    /// PR).
    #[builder(default)]
    pub goto_revision_calls: Mutex<Vec<(String, String)>>,
    #[builder(default)]
    pub create_calls: Mutex<Vec<(String, String)>>,
    #[builder(default)]
    pub release_calls: Mutex<Vec<String>>,
    #[builder(default)]
    pub active_leases: Mutex<Vec<CubeWorkspaceStatus>>,
    #[builder(default)]
    pub status_calls: Mutex<Vec<PathBuf>>,
    #[builder(default)]
    pub heartbeat_calls: Mutex<Vec<(String, Option<u64>)>>,
    #[builder(default)]
    pub force_release_calls: Mutex<Vec<(String, Option<String>)>>,
    /// Counts how many times `list_repos` has been invoked. Tests
    /// for the cold-pool probe assert this equals 1 across two
    /// dispatches against the same URL (probe is engine-lifetime
    /// deduped).
    #[builder(default)]
    pub list_repos_calls: Mutex<u32>,
    /// Snapshot returned by `list_repos`. Default is the empty
    /// slice — most tests don't exercise the cold-pool probe and
    /// the empty list short-circuits before any attention item is
    /// written.
    #[builder(default)]
    pub repos: Mutex<Vec<CubeRepoSummary>>,
    /// Runs once the lease call is accepted, before it returns: models a
    /// concurrent change (e.g. a sibling going live) landing mid-dispatch.
    pub on_lease: Option<LeaseHook>,
    #[builder(default)]
    pub fail_ensure: bool,
    /// When set, `ensure_repo` for this origin blocks for
    /// [`Self::slow_ensure_delay`] before returning. Models one item
    /// burning a chunk of the `cube repo ensure` timeout budget
    /// (`CUBE_REPO_ENSURE_TIMEOUT`, 60s in production) while the rest of
    /// the ready queue waits behind it.
    pub slow_ensure_origin: Option<String>,
    #[builder(default)]
    pub slow_ensure_delay: Duration,
    #[builder(default)]
    pub fail_lease: bool,
    /// When `fail_lease` is set, the inner error text. Defaults to
    /// `"cube workspace lease failed"`.
    pub fail_lease_inner: Option<String>,
    /// When `fail_lease` is set and this is `Some`, wrap `fail_lease_inner`
    /// as the inner cause under this outer context so tests can assert
    /// `{err:#}` persistence through `record_start_failure`.
    pub fail_lease_context: Option<String>,
    /// Panic on the next `lease_workspace` call (once). Models a spawned
    /// dispatch task aborting while the row is `claimed`, so tests can
    /// assert the RAII guard reverts the row to `ready`.
    #[builder(default)]
    pub panic_on_next_lease: AtomicBool,
    /// Model the anaplian failure-mode A: cube exits non-zero on a
    /// post-lease setup step, surfaced as a typed [`CubeCliError`]
    /// carrying the exit code + stderr (as the remote SSH adapter
    /// does). Lets a test assert those signals reach the dispatch
    /// event `details`.
    #[builder(default)]
    pub fail_lease_with_cube_cli_error: bool,
    /// Simulate cube refusing a `--prefer` request because the
    /// preferred workspace is held: `lease_workspace` errors when
    /// `prefer_workspace_id` is `Some(_)`. Models the "prefer set,
    /// no fallback" path — the engine should fail fast rather than
    /// silently landing on a different workspace.
    #[builder(default)]
    pub fail_lease_when_prefer_set: bool,
    /// Fail the first N lease calls (0-indexed), then succeed. Used
    /// to model a single bad workspace being skipped via `any_free`
    /// retry when `preferred_workspace_id=null`.
    #[builder(default)]
    pub fail_first_n_leases: usize,
    /// As `fail_first_n_leases`, but each failure is a typed [`CubeCliError`]
    /// (an unreachable remote or fetch failure).
    #[builder(default)]
    pub fail_first_n_cube_cli_leases: usize,
    #[builder(default)]
    pub fail_create: bool,
    #[builder(default)]
    pub fail_bookmark_create: bool,
    #[builder(default)]
    pub real_bookmarks: bool,
    /// Exercise actual checkout positioning as well as recovery in scratch jj repos.
    #[builder(default)]
    pub position_real_workspace: bool,
    #[builder(default)]
    pub bookmark_calls: Mutex<Vec<String>>,
    /// The `inherited_base` each bookmark creation was handed, in call order.
    #[builder(default)]
    pub bookmark_inherited_bases: Mutex<Vec<Option<String>>>,
    #[builder(default)]
    pub fail_goto: bool,
    #[builder(default)]
    pub positioning_refused: AtomicBool,
    pub refused_pr_state: Option<boss_host_execution::cube::RefusedPrState>,
    /// Runs after a successful `goto_workspace`, before dispatch runs pre-start
    /// head freshness checks or starts the worker run.
    pub on_goto: Option<LeaseHook>,
    pub goto_cube_error: Option<String>,
    /// Exit code for [`Self::goto_cube_error`]. Cube's unclassified PR
    /// lookup and head-fetch failures exit 2; defaults to 1.
    pub goto_cube_exit_code: Option<i32>,
    /// Fail the first N `goto_workspace` calls, then succeed.
    #[builder(default)]
    pub fail_first_n_goto: usize,
    /// Fail the first N `release_workspace` calls, then succeed.
    #[builder(default)]
    pub fail_first_n_releases: usize,
    /// Fail the first N execution-bookmark creations, then succeed.
    #[builder(default)]
    pub fail_first_n_bookmark_creates: usize,
    /// Fail the first N `positioned_parent` captures, then succeed.
    #[builder(default)]
    pub fail_first_n_positioned_parent: AtomicUsize,
    /// Runs after a successful `create_change`, before dispatch captures `@-`.
    pub on_create_change: Option<CreateChangeHook>,
    #[builder(default)]
    pub closed_pr: bool,
    pub goto_reset_bookmark: Option<String>,
    /// Make `recovery_pr_base` fail, as for a non-GitHub origin or a deleted PR base.
    #[builder(default)]
    pub fail_pr_base: AtomicBool,
    /// Base branch `recovery_pr_base` reports; defaults to `main`.
    #[builder(default)]
    pub pr_base: Mutex<Option<String>>,
    pub dirty_verified: Option<bool>,
    pub recovery_status: Option<CubeWorkspaceStatus>,
    pub workspace_root: Option<PathBuf>,
    #[builder(default)]
    pub next_workspace_id: Mutex<Option<String>>,
    /// Ordered queue of workspace IDs to return from successive
    /// `lease_workspace` calls. When non-empty, dequeues from the
    /// front; when empty, falls through to `next_workspace_id` or the
    /// default "mono-agent-001". Used by livelock tests that need the
    /// first lease call to return an occupied workspace and subsequent
    /// calls to return a free one.
    #[builder(default)]
    pub workspace_id_queue: Mutex<std::collections::VecDeque<String>>,
    /// Canned response for `list_workspaces` — lets a test model cube
    /// reporting a workspace still leased to a dead worker so the
    /// stale-lease reclaim path (issue #962) can be exercised.
    #[builder(default)]
    pub list_workspaces_response: Mutex<Vec<CubeWorkspaceStatus>>,
    /// When true, `list_workspaces` fails so a recovery retry can observe a
    /// transient registry fault without losing occupancy-keep evidence.
    #[builder(default)]
    pub list_workspaces_fail: AtomicBool,
    /// When set, `release_workspace` records its call and then parks on this
    /// gate until the test notifies it. Models the field condition behind the
    /// 2026-07-31 silent-abort incident: a `cube workspace release` that ran
    /// for minutes, holding the spawn-failure arm of `run_execution` open
    /// long enough for a cancel to land in the middle of it. A gate rather
    /// than a sleep so the window is deterministic instead of timing-tuned.
    pub release_gate: Option<Arc<tokio::sync::Notify>>,
    /// When true, `lease_workspace` records the call then waits forever.
    /// Models a cube lease hung behind `repo gc`.
    #[builder(default)]
    pub hang_lease: bool,
    /// When set, each `lease_workspace` call (counted in-flight) waits for
    /// a permit from this semaphore before proceeding, so a test releases
    /// leases one at a time.
    pub lease_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// When true, `lease_workspace` fails with an error whose chain holds a
    /// `tokio` elapsed deadline — what a transport that bounds itself
    /// reports — rather than hanging until the outer timeout.
    #[builder(default)]
    pub fail_lease_with_elapsed: bool,
    /// In-flight hung (or slow) lease calls. Tests for the per-repo bound
    /// read this to observe concurrency.
    #[builder(default)]
    pub in_flight_leases: std::sync::atomic::AtomicUsize,
    /// High-water mark of [`Self::in_flight_leases`].
    #[builder(default)]
    pub peak_in_flight_leases: std::sync::atomic::AtomicUsize,
    /// Signalled each time a hung lease call is entered.
    #[builder(default)]
    pub lease_entered: Arc<tokio::sync::Notify>,
}

impl FakeCubeClient {
    pub fn with_real_workspace(mut self, root: &std::path::Path) -> Self {
        boss_engine_test_git::jj::JjRepo::new(root);
        self.workspace_root = Some(root.to_path_buf());
        self.real_bookmarks = true;
        self.with_next_workspace_id("worker")
    }

    pub fn with_next_workspace_id(self, id: impl Into<String>) -> Self {
        *self.next_workspace_id.try_lock().expect("uncontended") = Some(id.into());
        self
    }

    pub fn with_workspace_id_queue(self, ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        *self.workspace_id_queue.try_lock().expect("uncontended") = ids.into_iter().map(|s| s.into()).collect();
        self
    }

    pub fn with_recovery_repo(self) -> Self {
        self.with_repos(vec![
            CubeRepoSummary::builder()
                .repo_id("mono")
                .origin(boss_work_db::test_support::TEST_REPO_REMOTE_URL)
                .main_branch("main")
                .workspace_root(PathBuf::from("/tmp"))
                .workspace_prefix("test")
                .build(),
        ])
    }

    pub fn with_repos(self, repos: Vec<CubeRepoSummary>) -> Self {
        *self.repos.try_lock().expect("uncontended") = repos;
        self
    }

    pub fn with_list_workspaces(self, rows: Vec<CubeWorkspaceStatus>) -> Self {
        *self.list_workspaces_response.try_lock().expect("uncontended") = rows;
        self
    }
}

boss_execution_contracts::stub_cube_client! { FakeCubeClient {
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
            return Err(boss_host_execution::cube::CubeCliError {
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
            return Err(boss_host_execution::cube::CubeCliError {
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
            return Err(boss_host_execution::cube::CubeCliError {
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
        if let Some(pr_state) = self.refused_pr_state {
            let state_str = match pr_state {
                boss_host_execution::cube::RefusedPrState::Merged => "MERGED",
                boss_host_execution::cube::RefusedPrState::Closed => "CLOSED",
            };
            return Err(boss_host_execution::cube::CubeCliError {
                host: "local".into(),
                exit_code: Some(2),
                stderr: serde_json::json!({
                    "error_kind": "workspace_positioning_refused",
                    "retryable": false,
                    "pr_state": state_str,
                    "error": format!(
                        "PR {pr} (spinyfin/mono) is {state_str} — cannot position on a non-open PR."
                    ),
                })
                .to_string(),
                stdout: String::new(),
            }
            .into());
        }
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
        if let Some(hook) = &self.on_goto {
            hook();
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
                .origin(boss_work_db::test_support::TEST_REPO_REMOTE_URL)
                .main_branch("main")
                .workspace_root(self.workspace_root.clone().unwrap())
                .workspace_prefix("test")
                .build()]);
        }
        Ok(repos)
    }
    async fn recovery_pr_base(&self, _origin: &str, _pr: u64) -> Result<String> {
        if self.closed_pr {
            return Err(boss_host_execution::recovery_pr::closed_recovery_pr_error());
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

pub async fn wait_for_execution_status(db: &WorkDb, execution_id: &str, expected: ExecutionStatus) {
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

pub fn test_work_item_name(work_item: &WorkItem) -> &str {
    match work_item {
        WorkItem::Product(product) => &product.name,
        WorkItem::Project(project) => &project.name,
        WorkItem::Task(task) | WorkItem::Chore(task) => &task.name,
    }
}

/// Helper: create a product + chore pair and return their ids. When
/// `pr_url` is `Some`, the chore's `pr_url` field is also set so that
/// `schedule_execution` picks it up for the reviewer positioning path.
pub fn make_pr_review_fixture(db: &WorkDb, pr_url: Option<&str>) -> (String, String) {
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
