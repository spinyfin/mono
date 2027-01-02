//! PR detector and workspace-diff stubs.

/// `DetectCall` and `StubPrDetector`.
///
/// Requires in scope: `Arc`, `HashMap`, `Result` (anyhow), tokio `Mutex`,
/// `async_trait`, `PrDetector`, `PrStatus`.
#[macro_export]
macro_rules! stub_pr_detector {
    () => {
        /// Captured arguments from one `detect_pr` call. Tests assert on
        /// these to confirm the branch name passed in is execution-unique
        /// (the AI #6 regression guard: sibling workers in other cube
        /// workspaces must derive different branch names from their own
        /// execution IDs).
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct DetectCall {
            pub repo_remote_url: String,
            pub expected_branch: String,
        }

        pub struct StubPrDetector {
            pub result: Mutex<Result<PrStatus, String>>,
            pub calls: std::sync::Mutex<Vec<DetectCall>>,
            /// Per-branch `Fresh` URLs consulted before `result`. A branch-keyed
            /// detector returns a different PR for every execution branch; tests
            /// with several executions use this so each binds its own PR (binding
            /// the same PR to several work items is refused by the foreign-PR
            /// guard, as it should be).
            pub fresh_url_by_branch: std::sync::Mutex<HashMap<String, String>>,
        }

        impl StubPrDetector {
            pub fn ok(value: Option<&str>) -> Arc<Self> {
                let status = match value {
                    Some(url) => PrStatus::Fresh { url: url.to_owned() },
                    None => PrStatus::None,
                };
                Self::ok_status(status)
            }

            pub fn ok_status(status: PrStatus) -> Arc<Self> {
                Arc::new(Self {
                    result: Mutex::new(Ok(status)),
                    calls: std::sync::Mutex::new(Vec::new()),
                    fresh_url_by_branch: std::sync::Mutex::new(HashMap::new()),
                })
            }

            pub fn err(message: &str) -> Arc<Self> {
                Arc::new(Self {
                    result: Mutex::new(Err(message.to_owned())),
                    calls: std::sync::Mutex::new(Vec::new()),
                    fresh_url_by_branch: std::sync::Mutex::new(HashMap::new()),
                })
            }

            /// Swap the status returned by subsequent `detect_pr` calls.
            /// Lets a test model a worker that's idle for a couple of Stops
            /// and then finally opens a PR.
            pub async fn set_result(&self, status: PrStatus) {
                *self.result.lock().await = Ok(status);
            }

            /// Swap subsequent `detect_pr` calls to a tool failure.
            pub async fn set_error(&self, message: &str) {
                *self.result.lock().await = Err(message.to_owned());
            }

            /// Make `detect_pr` report `Fresh { url }` for `expected_branch` only.
            pub fn set_fresh_for_branch(&self, expected_branch: &str, url: &str) {
                self.fresh_url_by_branch
                    .lock()
                    .expect("fresh_url_by_branch mutex poisoned")
                    .insert(expected_branch.to_owned(), url.to_owned());
            }

            pub fn call_count(&self) -> usize {
                self.calls
                    .lock()
                    .expect("StubPrDetector calls mutex poisoned")
                    .len()
            }

            pub fn calls_snapshot(&self) -> Vec<DetectCall> {
                self.calls
                    .lock()
                    .expect("StubPrDetector calls mutex poisoned")
                    .clone()
            }
        }

        #[async_trait]
        impl PrDetector for StubPrDetector {
            async fn detect_pr(&self, repo_remote_url: &str, expected_branch: &str) -> Result<PrStatus> {
                self.calls
                    .lock()
                    .expect("StubPrDetector calls mutex poisoned")
                    .push(DetectCall {
                        repo_remote_url: repo_remote_url.to_owned(),
                        expected_branch: expected_branch.to_owned(),
                    });
                if let Some(url) = self
                    .fresh_url_by_branch
                    .lock()
                    .expect("fresh_url_by_branch mutex poisoned")
                    .get(expected_branch)
                {
                    return Ok(PrStatus::Fresh { url: url.clone() });
                }
                let guard = self.result.lock().await;
                match &*guard {
                    Ok(value) => Ok(value.clone()),
                    Err(msg) => Err(anyhow::anyhow!(msg.clone())),
                }
            }
        }
    };
}

/// `StubWorkspaceDiffVerifier`.
///
/// Requires in scope: `Arc`, `Path`, `Result` (anyhow), `async_trait`,
/// `WorkspaceDiffVerifier`.
#[macro_export]
macro_rules! stub_workspace_diff_verifier {
    () => {
        pub struct StubWorkspaceDiffVerifier {
            pub result: Result<bool, String>,
            pub holds_pushed_commit: Result<bool, String>,
        }

        impl StubWorkspaceDiffVerifier {
            pub fn empty() -> Arc<Self> {
                Arc::new(Self {
                    result: Ok(true),
                    holds_pushed_commit: Ok(true),
                })
            }

            pub fn dirty() -> Arc<Self> {
                Arc::new(Self {
                    result: Ok(false),
                    holds_pushed_commit: Ok(true),
                })
            }

            pub fn without_pushed_commit() -> Arc<Self> {
                Arc::new(Self {
                    result: Ok(false),
                    holds_pushed_commit: Ok(false),
                })
            }

            pub fn err(message: &str) -> Arc<Self> {
                Arc::new(Self {
                    result: Err(message.to_owned()),
                    holds_pushed_commit: Err(message.to_owned()),
                })
            }
        }

        #[async_trait]
        impl WorkspaceDiffVerifier for StubWorkspaceDiffVerifier {
            async fn is_workspace_contribution_empty(&self, _workspace_path: &Path) -> Result<bool> {
                self.result.clone().map_err(anyhow::Error::msg)
            }

            async fn workspace_holds_pushed_commit(&self, _workspace_path: &Path, _commit_sha: &str) -> Result<bool> {
                self.holds_pushed_commit.clone().map_err(anyhow::Error::msg)
            }
        }
    };
}
