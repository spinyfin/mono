//! Test-only recipes parameterized by the execution contracts identity.

#[macro_export]
macro_rules! stub_cube_client {
    ([$($contracts:tt)*] $ty:ty { $($body:tt)* }) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [] @ensure_repo $($body)*);
    };

    // ── ensure_repo ─────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @ensure_repo async fn ensure_repo $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn ensure_repo $a -> $r $b] @lease_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @ensure_repo $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn ensure_repo(&self, _origin: &str) -> ::anyhow::Result<$($contracts)*::CubeRepoHandle> { ::core::unimplemented!() }
        ] @lease_workspace $($rest)*);
    };

    // ── lease_workspace ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @lease_workspace async fn lease_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn lease_workspace $a -> $r $b] @create_change $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @lease_workspace $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn lease_workspace(&self, _repo_id: &str, _task: &str, _prefer: ::core::option::Option<&str>, _allow_dirty: bool, _exclude: &[&str]) -> ::anyhow::Result<$($contracts)*::CubeWorkspaceLease> { ::core::unimplemented!() }
        ] @create_change $($rest)*);
    };

    // ── create_change ───────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @create_change async fn create_change $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn create_change $a -> $r $b] @goto_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @create_change $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn create_change(&self, _workspace_path: &::std::path::Path, _title: &str) -> ::anyhow::Result<$($contracts)*::CubeChangeHandle> { ::core::unimplemented!() }
        ] @goto_workspace $($rest)*);
    };

    // ── goto_workspace ──────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace async fn goto_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn goto_workspace $a -> $r $b] @goto_workspace_revision $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn goto_workspace(&self, _workspace_path: &::std::path::Path, _pr: u64) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @goto_workspace_revision $($rest)*);
    };

    // ── goto_workspace_revision ──────────────────────────────────────────────
    // Has a trait default (erroring) — same "unlisted keeps the default"
    // convention as rebase_workspace, since most doubles never exercise the
    // post-merge-review positioning path.
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace_revision async fn goto_workspace_revision $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn goto_workspace_revision $a -> $r $b] @rebase_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace_revision $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @rebase_workspace $($rest)*);
    };

    // ── rebase_workspace ────────────────────────────────────────────────────
    // Has a trait default (erroring), so when a double doesn't override it the
    // macro emits nothing and the default applies — matching how the many
    // pre-ladder stubs behave (they never drive rung 1).
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @rebase_workspace async fn rebase_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn rebase_workspace $a -> $r $b] @rebase_workspace_no_push $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @rebase_workspace $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @rebase_workspace_no_push $($rest)*);
    };

    // ── rebase_workspace_no_push ────────────────────────────────────────────
    // Also has a trait default (erroring) — same "unlisted keeps the default"
    // behaviour as `rebase_workspace`, used by the speculative-conflict
    // prediction sweep.
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @rebase_workspace_no_push async fn rebase_workspace_no_push $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn rebase_workspace_no_push $a -> $r $b] @push_resolution $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @rebase_workspace_no_push $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @push_resolution $($rest)*);
    };

    // ── push_resolution ─────────────────────────────────────────────────────
    // Has a trait default (erroring), same convention as rebase_workspace.
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @push_resolution async fn push_resolution $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn push_resolution $a -> $r $b] @verify_deletion_tripwire $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @push_resolution $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @verify_deletion_tripwire $($rest)*);
    };

    // ── verify_deletion_tripwire ────────────────────────────────────────────
    // Has a trait default (fails open, empty findings) — same "unlisted keeps
    // the default" convention as rebase_workspace/push_resolution: a double
    // that doesn't script this never makes a network call.
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @verify_deletion_tripwire async fn verify_deletion_tripwire $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn verify_deletion_tripwire $a -> $r $b] @pr_head_sha $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @verify_deletion_tripwire $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @pr_head_sha $($rest)*);
    };

    // ── pr_head_sha ─────────────────────────────────────────────────────────
    // Has a trait default (`None`): unlisted keeps it.
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @pr_head_sha async fn pr_head_sha $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn pr_head_sha $a -> $r $b] @release_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @pr_head_sha $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @release_workspace $($rest)*);
    };

    // ── release_workspace ───────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @release_workspace async fn release_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn release_workspace $a -> $r $b] @release_workspace_with_reset $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @release_workspace $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn release_workspace(&self, _lease_id: &str) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @release_workspace_with_reset $($rest)*);
    };

    // ── release_workspace_with_reset ────────────────────────────────────────
    // Has a trait default (delegates to release_workspace).
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @release_workspace_with_reset async fn release_workspace_with_reset $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn release_workspace_with_reset $a -> $r $b] @workspace_status $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @release_workspace_with_reset $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*] @workspace_status $($rest)*);
    };

    // ── workspace_status ────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @workspace_status async fn workspace_status $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn workspace_status $a -> $r $b] @heartbeat_lease $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @workspace_status $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn workspace_status(&self, _workspace_path: &::std::path::Path) -> ::anyhow::Result<$($contracts)*::CubeWorkspaceStatus> { ::core::unimplemented!() }
        ] @heartbeat_lease $($rest)*);
    };

    // ── heartbeat_lease ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @heartbeat_lease async fn heartbeat_lease $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn heartbeat_lease $a -> $r $b] @force_release_lease $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @heartbeat_lease $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: ::core::option::Option<u64>) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @force_release_lease $($rest)*);
    };

    // ── force_release_lease ─────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @force_release_lease async fn force_release_lease $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn force_release_lease $a -> $r $b] @list_workspaces $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @force_release_lease $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn force_release_lease(&self, _lease_id: &str, _reason: ::core::option::Option<&str>) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @list_workspaces $($rest)*);
    };

    // ── list_workspaces ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @list_workspaces async fn list_workspaces $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn list_workspaces $a -> $r $b] @list_repos $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @list_workspaces $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn list_workspaces(&self) -> ::anyhow::Result<::std::vec::Vec<$($contracts)*::CubeWorkspaceStatus>> {
                ::std::result::Result::Ok(::std::vec::Vec::new())
            }
        ] @list_repos $($rest)*);
    };

    // ── list_repos ──────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @list_repos async fn list_repos $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn list_repos $a -> $r $b] @done $($rest)*);
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @list_repos $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)*
            async fn list_repos(&self) -> ::anyhow::Result<::std::vec::Vec<$($contracts)*::CubeRepoSummary>> { ::core::unimplemented!() }
        ] @done $($rest)*);
    };

    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @done async fn recovery_pr_base $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_cube_client!(@munch [$($contracts)*] $ty [$($acc)* async fn recovery_pr_base $a -> $r $b] @done $($rest)*);
    };

    // ── emit ────────────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @done) => {
        #[::async_trait::async_trait]
        impl $($contracts)*::CubeClient for $ty {
            $($acc)*
            async fn positioned_parent(&self, _workspace: &::std::path::Path) -> ::anyhow::Result<::std::string::String> {
                Ok("test-positioned-parent".to_owned())
            }
            async fn create_execution_bookmark(&self, workspace: &::std::path::Path, execution_id: &str, _predecessor: Option<&::boss_engine_recovery::execution_bookmark::ExecutionBookmark>, _inherited_base: Option<&str>) -> ::anyhow::Result<::boss_engine_recovery::execution_bookmark::ExecutionBookmark> {
                Ok(::boss_engine_recovery::execution_bookmark::ExecutionBookmark {
                    execution_id: execution_id.to_owned(),
                    repo_path: workspace.to_path_buf(),
                    host_id: "local".to_owned(),
                    base_commit: None,
                    pr_head_before: None,
                })
            }
        }
    };
    (@munch [$($contracts:tt)*] $ty:ty [$($acc:tt)*] @done async fn create_execution_bookmark $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        #[::async_trait::async_trait]
        impl $($contracts)*::CubeClient for $ty {
            $($acc)*
            async fn create_execution_bookmark $a -> $r $b
            $($rest)*
        }
    };
}

/// Define the shared successful cube and runner doubles for a contracts crate.
#[macro_export]
macro_rules! successful_execution_doubles {
    ($contracts:ident) => {
        $crate::successful_execution_doubles!(@with $contracts [$crate::stub_cube_client] [[$contracts]]);
    };
    ($contracts:ident, $($stub:ident)::+) => {
        $crate::successful_execution_doubles!(@with $contracts [$($stub)::+] []);
    };
    (@with $contracts:ident [$($stub:tt)*] [$($prefix:tt)*]) => {
        mod successful_execution_doubles {
use std::path::{Path, PathBuf};

use anyhow::Result;
use $contracts::{RunOutcome, RunWaitState};
use boss_host_execution::types::{
    CubeChangeHandle, CubeRepoHandle, CubeRepoSummary, CubeWorkspaceLease, CubeWorkspaceStatus,
};
use boss_protocol::{WorkExecution, WorkItem};

pub struct AlwaysSucceedsCube;
pub struct AlwaysSucceedsRunner;
$($stub)*!($($prefix)* AlwaysSucceedsCube {
    async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
        Ok(CubeRepoHandle {
            repo_id: "test-repo".to_owned(),
        })
    }

    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        prefer_workspace_id: Option<&str>,
        _allow_dirty: bool,
        _exclude_workspace_ids: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        let workspace_id = prefer_workspace_id
            .map(str::to_owned)
            .unwrap_or_else(|| "test-workspace-001".to_owned());
        Ok(CubeWorkspaceLease {
            lease_id: "test-lease-1".to_owned(),
            workspace_path: PathBuf::from(format!("/tmp/{workspace_id}")),
            workspace_id,
            dirty_verified: None,
        })
    }

    async fn create_change(&self, _workspace_path: &Path, _title: &str) -> Result<CubeChangeHandle> {
        Ok(CubeChangeHandle {
            change_id: "test-change-1".to_owned(),
        })
    }

    async fn goto_workspace(&self, _workspace_path: &Path, _pr: u64) -> Result<()> {
        Ok(())
    }

    async fn goto_workspace_revision(&self, _workspace_path: &Path, _sha: &str) -> Result<()> {
        Ok(())
    }

    async fn release_workspace(&self, _lease_id: &str) -> Result<()> {
        Ok(())
    }

    async fn workspace_status(&self, workspace_path: &Path) -> Result<CubeWorkspaceStatus> {
        Ok(CubeWorkspaceStatus::builder()
            .workspace_id("test-workspace-001")
            .workspace_path(workspace_path.to_path_buf())
            .state("leased")
            .lease_id("test-lease-1")
            .holder("boss/0")
            .task("test task")
            .leased_at_epoch_s(1_700_000_000)
            .lease_expires_at_epoch_s(1_700_001_800)
            .build())
    }

    async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: Option<u64>) -> Result<()> {
        Ok(())
    }

    async fn force_release_lease(&self, _lease_id: &str, _reason: Option<&str>) -> Result<()> {
        Ok(())
    }

    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(vec![])
    }

    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(vec![])
    }

});

#[::async_trait::async_trait]
impl $contracts::ExecutionRunner for AlwaysSucceedsRunner {
    async fn run_execution(
        &self,
        _worker_id: &str,
        execution: &WorkExecution,
        _work_item: &WorkItem,
        _workspace_path: &Path,
        _cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        Ok(RunOutcome {
            wait_state: RunWaitState::WorkerPaneAlive,
            result_summary: Some(format!("test run finished for {}", execution.id)),
            attention: None,
            slot_id: None,
            spawn_config: None,
        })
    }
}

}
pub use successful_execution_doubles::{AlwaysSucceedsCube, AlwaysSucceedsRunner};
};
}

/// Define `make_session_sink` and a `FixtureSession` wrapper for a
/// `boss_rpc_session_queue` variant (production or `test_support`).
#[macro_export]
macro_rules! session_sink_adapter {
    ($queue_crate:ident, $session_ty:ident, $metrics:expr) => {
        pub fn make_session_sink() -> ::std::sync::Arc<$queue_crate::session_queue::SessionSink> {
            let (shutdown_tx, _shutdown_rx) = ::tokio::sync::oneshot::channel::<()>();
            ::std::sync::Arc::new($queue_crate::session_queue::SessionSink::new(
                shutdown_tx,
                $metrics,
            ))
        }

        pub struct $session_ty<S = ::std::sync::Arc<$queue_crate::session_queue::SessionSink>>(pub S);

        #[::async_trait::async_trait]
        impl<S: ::std::ops::Deref<Target = $queue_crate::session_queue::SessionSink> + Send + Sync>
            ::boss_engine_app_test_support::session_fixtures::FixtureSession for $session_ty<S>
        {
            async fn next(&self) -> Option<::boss_protocol::FrontendEventEnvelope> {
                self.0.next_laned().await.map(|(_, envelope)| envelope)
            }
            fn close(&self) {
                self.0.close();
            }
            fn complete_response_delivery(&self, request: Option<&str>, delivered: bool) {
                self.0.complete_response_delivery(request, delivered);
            }
        }
    };
}
