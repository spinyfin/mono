//! Cube and pane recorders.

/// `StubCubeClient` and `RecordingPaneReleaser`.
///
/// Requires in scope: `Result` (anyhow), tokio `Mutex`, `async_trait`,
/// `CubeWorkspaceStatus`, `CubeRepoSummary`, `PaneReleaseOutcome`,
/// `WorkerPaneReleaser`, and a `stub_cube_client!` bound to the expanding
/// crate's execution contracts.
#[macro_export]
macro_rules! recording_completion_services {
    () => {
        #[derive(Default)]
        pub struct StubCubeClient {
            pub release_calls: Mutex<Vec<String>>,
        }

        stub_cube_client! { StubCubeClient {
            async fn release_workspace(&self, lease_id: &str) -> Result<()> {
                self.release_calls.lock().await.push(lease_id.to_owned());
                Ok(())
            }
            async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
                Ok(())
            }
            async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
                Ok(())
            }
            async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
                Ok(Vec::new())
            }
            async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
                Ok(Vec::new())
            }
        } }

        #[derive(Default)]
        pub struct RecordingPaneReleaser {
            pub calls: Mutex<Vec<String>>,
            /// When set, `release_pane` reports this instead of the default
            /// `Reaped` — lets a test simulate a worker still mid-spawn
            /// (no slot mapped → `NoLiveWorker`) so the lease-release gate
            /// can be exercised.
            pub outcome: std::sync::Mutex<Option<PaneReleaseOutcome>>,
        }

        impl RecordingPaneReleaser {
            pub fn with_outcome(outcome: PaneReleaseOutcome) -> Self {
                Self {
                    calls: Mutex::default(),
                    outcome: std::sync::Mutex::new(Some(outcome)),
                }
            }
        }

        #[async_trait]
        impl WorkerPaneReleaser for RecordingPaneReleaser {
            async fn release_pane(&self, run_id: &str) -> PaneReleaseOutcome {
                self.calls.lock().await.push(run_id.to_owned());
                self.outcome
                    .lock()
                    .expect("RecordingPaneReleaser outcome mutex poisoned")
                    .unwrap_or(PaneReleaseOutcome::Reaped)
            }
        }
    };
}
