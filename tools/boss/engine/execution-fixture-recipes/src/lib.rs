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

/// `RecordingPublisher` and `RecordingPublisherWithFlag`, the recording
/// execution publisher.
///
/// Requires in scope: `ExecutionPublisher`, `FrontendEvent`, tokio `Mutex`,
/// `async_trait` and every other name the publisher trait signature mentions.
#[macro_export]
macro_rules! recording_publisher {
    () => {
        /// Test-only [`ExecutionPublisher`] that records every call it receives.
        ///
        /// All three [`ExecutionPublisher`] call kinds are captured behind public
        /// fields, so a single recorder serves every module that needs to assert on
        /// publisher activity:
        ///
        /// - `publish_calls` — `(execution_id, work_item_id, status, reason)` 4-tuples
        ///   from [`publish`](ExecutionPublisher::publish).
        /// - `events` — `(product_id, work_item_id, reason)` triples from
        ///   [`publish_work_item_changed`](ExecutionPublisher::publish_work_item_changed).
        /// - `typed_events` — `(product_id, event)` pairs from
        ///   [`publish_frontend_event_on_product`](ExecutionPublisher::publish_frontend_event_on_product).
        ///
        /// The `conflict_watch`, `ci_watch`, `completion`, `coordinator`,
        /// `merge_poller`, and `populator` test modules all previously hand-rolled a
        /// near-duplicate recorder over some subset of these fields; this canonical
        /// copy is a superset of every one, so it replaces all of them. Module-specific
        /// query helpers live in the `impl` block below.
        #[derive(Default)]
        pub struct RecordingPublisher {
            pub publish_calls: Mutex<Vec<(String, String, String, String)>>,
            pub events: Mutex<Vec<(String, String, String)>>,
            /// The subset of `events` published through
            /// `publish_work_item_runtime_changed` (runtime-class invalidations).
            pub runtime_events: Mutex<Vec<(String, String, String)>>,
            pub typed_events: Mutex<Vec<(String, FrontendEvent)>>,
            pub pr_reconcile_requests: Mutex<Vec<String>>,
        }

        /// [`RecordingPublisher`] that reports one extra feature flag as enabled.
        ///
        /// Default recorders keep `feature_flag_enabled` false so a test must opt
        /// into a default-ON production flag when it exercises that path.
        pub struct RecordingPublisherWithFlag {
            inner: RecordingPublisher,
            flag: String,
        }

        impl Deref for RecordingPublisherWithFlag {
            type Target = RecordingPublisher;

            fn deref(&self) -> &RecordingPublisher {
                &self.inner
            }
        }

        impl RecordingPublisher {
            /// Recorder that reports `flag` as enabled.
            pub fn with_enabled_flag(flag: impl Into<String>) -> RecordingPublisherWithFlag {
                RecordingPublisherWithFlag {
                    inner: Self::default(),
                    flag: flag.into(),
                }
            }

            /// Reasons published as runtime-class invalidations, in order.
            pub async fn runtime_reasons(&self) -> Vec<String> {
                self.runtime_events
                    .lock()
                    .await
                    .iter()
                    .map(|(_, _, reason)| reason.clone())
                    .collect()
            }

            /// `publish_work_item_changed` reasons with poll-state housekeeping
            /// (`pr_poll_state_updated`) filtered out, so lifecycle-focused assertions
            /// don't have to account for the background sweep's bookkeeping writes.
            pub async fn lifecycle_reasons(&self) -> Vec<String> {
                self.events
                    .lock()
                    .await
                    .iter()
                    .filter(|(_, _, reason)| reason != "pr_poll_state_updated")
                    .map(|(_, _, reason)| reason.clone())
                    .collect()
            }

            /// Count of `CiFailureCleared` frontend events broadcast for `pr_url`.
            pub async fn ci_failure_cleared_count(&self, pr_url: &str) -> usize {
                self.typed_events
                    .lock()
                    .await
                    .iter()
                    .filter(|(_, e)| {
                        matches!(
                            e,
                            FrontendEvent::CiFailureCleared { pr_url: p, .. } if p == pr_url
                        )
                    })
                    .count()
            }

            /// Count of `AttentionCreated` frontend events published.
            pub async fn attentions_created(&self) -> usize {
                self.typed_events
                    .lock()
                    .await
                    .iter()
                    .filter(|(_, e)| matches!(e, FrontendEvent::AttentionCreated { .. }))
                    .count()
            }

            /// Count of legacy `AttentionItemCreated` frontend events published.
            /// `FrontendEvent::AttentionItemCreated` is still a live wire variant
            /// published from several production sites outside the populator (e.g.
            /// `completion.rs`, `conflict_ladder.rs`) — this counter stays
            /// alongside `attentions_created` rather than replacing it.
            pub async fn attention_items_created(&self) -> usize {
                self.typed_events
                    .lock()
                    .await
                    .iter()
                    .filter(|(_, e)| matches!(e, FrontendEvent::AttentionItemCreated { .. }))
                    .count()
            }

            /// `Some(n)` — a `WorkItemsCreated` event was published carrying `n`
            /// items. `None` if no such event was published.
            pub async fn work_items_created_len(&self) -> Option<usize> {
                self.typed_events.lock().await.iter().find_map(|(_, e)| match e {
                    FrontendEvent::WorkItemsCreated { items } => Some(items.len()),
                    _ => None,
                })
            }
        }

        #[async_trait]
        impl ExecutionPublisher for RecordingPublisher {
            async fn request_pr_reconcile(&self, pr_url: &str) {
                self.pr_reconcile_requests.lock().await.push(pr_url.to_owned());
            }

            async fn publish(&self, execution_id: &str, work_item_id: &str, status: &str, reason: &str) {
                self.publish_calls.lock().await.push((
                    execution_id.to_owned(),
                    work_item_id.to_owned(),
                    status.to_owned(),
                    reason.to_owned(),
                ));
            }
            async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
                self.events
                    .lock()
                    .await
                    .push((product_id.to_owned(), work_item_id.to_owned(), reason.to_owned()));
            }
            async fn publish_work_item_runtime_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
                self.runtime_events
                    .lock()
                    .await
                    .push((product_id.to_owned(), work_item_id.to_owned(), reason.to_owned()));
                self.publish_work_item_changed(product_id, work_item_id, reason).await;
            }
            async fn publish_frontend_event_on_product(&self, product_id: &str, event: FrontendEvent) {
                let projection = match &event {
                    FrontendEvent::ConflictResolutionStarted {
                        attempt, attempt_id, ..
                    }
                    | FrontendEvent::CiRemediationStarted {
                        attempt, attempt_id, ..
                    } => Some((attempt, attempt_id, "started")),
                    FrontendEvent::ConflictResolutionSucceeded {
                        attempt, attempt_id, ..
                    }
                    | FrontendEvent::CiRemediationSucceeded {
                        attempt, attempt_id, ..
                    } => Some((attempt, attempt_id, "succeeded")),
                    FrontendEvent::ConflictResolutionFailed {
                        attempt, attempt_id, ..
                    }
                    | FrontendEvent::CiRemediationFailed {
                        attempt, attempt_id, ..
                    } => Some((attempt, attempt_id, "failed")),
                    FrontendEvent::ConflictResolutionAbandoned {
                        attempt, attempt_id, ..
                    }
                    | FrontendEvent::CiRemediationAbandoned {
                        attempt, attempt_id, ..
                    } => Some((attempt, attempt_id, "abandoned")),
                    _ => None,
                };
                if let Some((row, id, status)) = projection {
                    assert_eq!(&row.id, id);
                    assert_eq!(row.product_id, product_id);
                    assert!(row.work_item_id.is_some());
                    assert!(!row.created_at.is_empty());
                    if status == "started" {
                        assert!(matches!(row.status.as_str(), "pending" | "running"));
                    } else {
                        assert_eq!(row.status, status);
                        assert!(row.finished_at.is_some());
                    }
                }
                self.typed_events.lock().await.push((product_id.to_owned(), event));
            }
        }

        #[async_trait]
        impl ExecutionPublisher for RecordingPublisherWithFlag {
            fn feature_flag_enabled(&self, flag_name: &str) -> bool {
                flag_name == self.flag
            }

            async fn request_pr_reconcile(&self, pr_url: &str) {
                self.inner.request_pr_reconcile(pr_url).await;
            }

            async fn publish(&self, execution_id: &str, work_item_id: &str, status: &str, reason: &str) {
                self.inner.publish(execution_id, work_item_id, status, reason).await;
            }

            async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
                self.inner
                    .publish_work_item_changed(product_id, work_item_id, reason)
                    .await;
            }

            async fn publish_work_item_runtime_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
                self.inner
                    .publish_work_item_runtime_changed(product_id, work_item_id, reason)
                    .await;
            }

            async fn publish_frontend_event_on_product(&self, product_id: &str, event: FrontendEvent) {
                self.inner.publish_frontend_event_on_product(product_id, event).await;
            }
        }
    };
}
