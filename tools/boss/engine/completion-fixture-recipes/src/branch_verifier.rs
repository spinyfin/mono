//! Branch-verifier stub.

/// `StubBranchVerifier` and its builder defaults.
///
/// Requires in scope: `Arc`, `HashMap`, `Result` (anyhow), tokio `Mutex`,
/// `async_trait`, `BranchVerifier`; the expanding crate depends on `bon` and
/// `git_utils`.
#[macro_export]
macro_rules! stub_branch_verifier {
    () => {
        type VerificationGate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

        /// Configurable branch verifier for tests. Returns a fixed
        /// `headRefName` (or error), a fixed `headRefOid` (or error), and a
        /// fixed diff line count (or error) without shelling out to `gh`.
        ///
        /// Constructed via [`Self::ok`] / [`Self::err`], which delegate to the
        /// derived builder — every field but `result` carries a `#[builder(default
        /// = ...)]` stand-in, so both constructors only ever set `result` and the
        /// builder earns its keep instead of being redundant with two hand-written
        /// struct literals.
        #[derive(bon::Builder)]
        #[builder(on(String, into))]
        pub struct StubBranchVerifier {
            #[builder(default = std::sync::Mutex::new(None))]
            pub head_oid_gate: std::sync::Mutex<Option<VerificationGate>>,
            pub result: Result<String, String>,
            /// `headRefOid` returned by `fetch_pr_head_oid`. Defaults to a stable
            /// stand-in so tests that don't touch the SHA-delta path don't need to
            /// wire one explicitly. Tests that exercise the gate call
            /// [`StubBranchVerifier::set_head_oid`] to override.
            #[builder(default = Mutex::new(Ok("oid_unknown".to_owned())))]
            pub head_oid_result: Mutex<Result<String, String>>,
            /// `headRefOid` returned by the direct, teardown-time REST read. This is
            /// deliberately independent from `head_oid_result`: an ordinary
            /// SHA-delta read can fail without making the later fresh finalization
            /// read fail as well.
            #[builder(default = Mutex::new(Ok("oid_unknown".to_owned())))]
            pub fresh_head_oid_result: Mutex<Result<String, String>>,
            #[builder(default = Mutex::new(std::collections::VecDeque::new()))]
            pub fresh_head_sequence: Mutex<std::collections::VecDeque<Result<String, String>>>,
            #[builder(default = std::sync::atomic::AtomicUsize::new(0))]
            pub fresh_head_calls: std::sync::atomic::AtomicUsize,
            pub fresh_head_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
            /// Line count returned by `fetch_diff_line_count`. Defaults to
            /// `999` (non-trivial) so tests that don't exercise the skip gate
            /// never accidentally trigger a skip.
            #[builder(default = Mutex::new(Ok(999)))]
            pub diff_line_count_result: Mutex<Result<u64, String>>,
            /// Body returned by `fetch_pr_title_and_body`. Defaults to empty —
            /// tests that care override via `set_body`.
            #[builder(default = Mutex::new(Ok(String::new())))]
            pub body_result: Mutex<Result<String, String>>,
            /// Title returned by `fetch_pr_title_and_body`. Defaults to empty,
            /// same as `body_result` — tests that care override via `set_title`.
            #[builder(default = Mutex::new(Ok(String::new())))]
            pub title_result: Mutex<Result<String, String>>,
            /// `baseRefName` returned by `fetch_pr_base_ref`. Defaults to a fixed
            /// stand-in; tests that exercise the pure-rebase gate's CI-remediation
            /// arm (no base branch on the attempt row) override via
            /// [`StubBranchVerifier::set_base_ref`].
            #[builder(default = Mutex::new(Ok("base_unknown".to_owned())))]
            pub base_ref_result: Mutex<Result<String, String>>,
            #[builder(default = Mutex::new(Ok("unchanged-base".to_owned())))]
            pub merge_base_result: Mutex<Result<String, String>>,
            /// Signatures returned by `fetch_diff_signature`, keyed by the exact
            /// `(base, head)` argument pair. A pair with no configured entry
            /// returns an error identifying the unexpected pair — so a
            /// pure-rebase gate test that gets the base wrong (the AI #1
            /// regression this guards) fails loudly with "don't skip" instead of
            /// silently matching by `head` alone.
            #[builder(default = Mutex::new(HashMap::new()))]
            pub diff_signature_results: Mutex<HashMap<(String, String), Result<String, String>>>,
            /// Every `(base, head)` pair `fetch_diff_signature` was actually
            /// called with, in call order. Lets a test assert the exact pairs the
            /// gate requested, not just the resulting skip/no-skip outcome.
            #[builder(default = Mutex::new(Vec::new()))]
            pub diff_signature_calls: Mutex<Vec<(String, String)>>,
            /// Per-PR `headRefName` overrides consulted by `fetch_pr_head_ref`
            /// before `result`. Lets a test stage several candidate URLs whose PRs
            /// live on different branches — the multi-URL publish-output shape the
            /// branch check must pick through — instead of one branch for every PR.
            #[builder(default = std::sync::Mutex::new(HashMap::new()))]
            pub head_ref_by_pr: std::sync::Mutex<HashMap<u64, String>>,
            /// Every PR number `fetch_pr_head_ref` was asked about, in call order.
            #[builder(default = std::sync::Mutex::new(Vec::new()))]
            pub head_ref_calls: std::sync::Mutex<Vec<u64>>,
            /// Every PR number `fetch_pr_head_oid` was asked about, in call order.
            /// Lets a test prove a path reached SHA-delta after another arm
            /// already stamped the same PR's head.
            #[builder(default = std::sync::Mutex::new(Vec::new()))]
            pub head_oid_calls: std::sync::Mutex<Vec<u64>>,
            /// Every `(pr_url, body)` handed to `post_pr_comment`, in call order.
            #[builder(default = std::sync::Mutex::new(Vec::new()))]
            pub posted_comments: std::sync::Mutex<Vec<(String, String)>>,
            /// Per-`(base, head)` responses for `fetch_compare_files_json`.
            #[builder(default = Mutex::new(HashMap::new()))]
            pub compare_files_results: Mutex<HashMap<(String, String), Result<String, String>>>,
            /// Per-`(base, head)` responses for `fetch_is_ancestor`.
            #[builder(default = Mutex::new(HashMap::new()))]
            pub is_ancestor_results: Mutex<HashMap<(String, String), Result<bool, String>>>,
        }

        impl StubBranchVerifier {
            /// Make `fetch_pr_head_ref` report `branch` for PR `pr_number` only;
            /// other PRs keep falling through to `result`.
            pub fn set_head_ref_for(&self, pr_number: u64, branch: &str) {
                self.head_ref_by_pr
                    .lock()
                    .expect("head_ref_by_pr mutex poisoned")
                    .insert(pr_number, branch.to_owned());
            }

            /// PR numbers `fetch_pr_head_ref` was called with, in order.
            pub fn head_ref_calls_snapshot(&self) -> Vec<u64> {
                self.head_ref_calls
                    .lock()
                    .expect("head_ref_calls mutex poisoned")
                    .clone()
            }

            /// Comments posted through `post_pr_comment`, in order.
            pub fn posted_comments_snapshot(&self) -> Vec<(String, String)> {
                self.posted_comments
                    .lock()
                    .expect("posted_comments mutex poisoned")
                    .clone()
            }

            /// PR numbers `fetch_pr_head_oid` was called with, in order.
            pub fn head_oid_calls_snapshot(&self) -> Vec<u64> {
                self.head_oid_calls
                    .lock()
                    .expect("head_oid_calls mutex poisoned")
                    .clone()
            }

            /// Verifier that always reports the given branch name for
            /// `fetch_pr_head_ref`; every other field takes its builder default.
            pub fn ok(branch: &str) -> Arc<Self> {
                Arc::new(Self::builder().result(Ok(branch.to_owned())).build())
            }

            /// Verifier that always returns a transient API error from
            /// `fetch_pr_head_ref`. Used to test that a branch-verification
            /// failure does NOT discard the staged URL (it is preserved for
            /// the next sweep to retry).
            pub fn err(message: &str) -> Arc<Self> {
                Arc::new(Self::builder().result(Err(message.to_owned())).build())
            }

            /// Override the `headRefOid` returned by `fetch_pr_head_oid`.
            /// Used by the SHA-delta gate tests to simulate a PR whose
            /// head has (or has not) moved during the worker's run.
            pub async fn set_head_oid(&self, oid: Result<String, String>) {
                *self.head_oid_result.lock().await = oid;
            }

            /// Make `fetch_pr_head_oid` fail the way a missing PR or rejected
            /// credentials do: a typed error that retrying cannot fix.
            pub async fn set_head_oid_deterministic_failure(&self, message: &str) {
                *self.head_oid_result.lock().await = Err(format!("{DETERMINISTIC_FAILURE_PREFIX}{message}"));
            }

            /// Override the head returned by the direct, teardown-time REST read.
            pub async fn set_fresh_head_oid(&self, oid: Result<String, String>) {
                *self.fresh_head_oid_result.lock().await = oid;
            }

            /// Override the diff line count returned by `fetch_diff_line_count`.
            /// Tests that exercise the no-op / trivial-diff skip gate use this to
            /// simulate a pure rebase (0 lines) or trivially small change.
            pub async fn set_diff_line_count(&self, count: Result<u64, String>) {
                *self.diff_line_count_result.lock().await = count;
            }

            /// Override the body returned by `fetch_pr_body`. Used by the
            /// metadata-only CI-fix gate tests to simulate the live PR body
            /// the worker did (or did not) edit during its run.
            pub async fn set_body(&self, body: Result<String, String>) {
                *self.body_result.lock().await = body;
            }

            /// Override the title returned by `fetch_pr_title_and_body`.
            pub async fn set_title(&self, title: Result<String, String>) {
                *self.title_result.lock().await = title;
            }

            /// Override the `baseRefName` returned by `fetch_pr_base_ref`.
            pub async fn set_base_ref(&self, base_ref: Result<String, String>) {
                *self.base_ref_result.lock().await = base_ref;
            }

            /// Configure the diff signature `fetch_diff_signature` returns when
            /// called with the exact `(base, head)` pair. Pure-rebase gate tests
            /// set the same signature for `(base_ref, pre_head)` and
            /// `(base_ref, post_head)` to simulate a clean rebase, or different
            /// signatures to simulate one that also changed content.
            pub async fn set_diff_signature(&self, base: &str, head: &str, sig: Result<String, String>) {
                self.diff_signature_results
                    .lock()
                    .await
                    .insert((base.to_owned(), head.to_owned()), sig);
            }

            /// Every `(base, head)` pair `fetch_diff_signature` was called with,
            /// in call order.
            pub async fn diff_signature_calls_snapshot(&self) -> Vec<(String, String)> {
                self.diff_signature_calls.lock().await.clone()
            }
        }

        /// Marks a stubbed head lookup failure as deterministic.
        const DETERMINISTIC_FAILURE_PREFIX: &str = "\u{0}deterministic:";

        #[async_trait]
        impl BranchVerifier for StubBranchVerifier {
            async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> Result<String> {
                self.head_ref_calls
                    .lock()
                    .expect("head_ref_calls mutex poisoned")
                    .push(_pr_number);
                if let Some(branch) = self
                    .head_ref_by_pr
                    .lock()
                    .expect("head_ref_by_pr mutex poisoned")
                    .get(&_pr_number)
                {
                    return Ok(branch.clone());
                }
                match &self.result {
                    Ok(branch) => Ok(branch.clone()),
                    Err(msg) => Err(anyhow::anyhow!(msg.clone())),
                }
            }

            async fn fetch_pr_head_oid(&self, _repo_slug: &str, pr_number: u64) -> Result<String> {
                let gate = self.head_oid_gate.lock().unwrap().take();
                if let Some((entered, release)) = gate {
                    entered.notify_one();
                    release.notified().await;
                }
                self.head_oid_calls
                    .lock()
                    .expect("head_oid_calls mutex poisoned")
                    .push(pr_number);
                let guard = self.head_oid_result.lock().await;
                match &*guard {
                    Ok(oid) => Ok(oid.clone()),
                    Err(msg) => match msg.strip_prefix(DETERMINISTIC_FAILURE_PREFIX) {
                        Some(message) => Err(git_utils::gh_cli::GhError::new(
                            git_utils::gh_cli::GhErrorKind::Deterministic,
                            message,
                        )
                        .into()),
                        None => Err(git_utils::gh_cli::error_from_stderr("gh pr view", msg)),
                    },
                }
            }

            async fn fetch_pr_head_oid_fresh(&self, _repo_slug: &str, _pr_number: u64) -> Result<String> {
                self.fresh_head_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(result) = self.fresh_head_sequence.lock().await.pop_front() {
                    return result.map_err(|msg| anyhow::anyhow!(msg));
                }
                if let Some((entered, release)) = &self.fresh_head_gate {
                    entered.notify_one();
                    release.notified().await;
                }
                let guard = self.fresh_head_oid_result.lock().await;
                match &*guard {
                    Ok(oid) => Ok(oid.clone()),
                    Err(msg) => Err(anyhow::anyhow!(msg.clone())),
                }
            }

            async fn fetch_diff_line_count(&self, _repo_slug: &str, _base: &str, _head: &str) -> Result<u64> {
                let guard = self.diff_line_count_result.lock().await;
                match &*guard {
                    Ok(count) => Ok(*count),
                    Err(msg) => Err(anyhow::anyhow!(msg.clone())),
                }
            }

            async fn fetch_pr_base_ref(&self, _repo_slug: &str, _pr_number: u64) -> Result<String> {
                let guard = self.base_ref_result.lock().await;
                match &*guard {
                    Ok(base) => Ok(base.clone()),
                    Err(msg) => Err(anyhow::anyhow!(msg.clone())),
                }
            }

            async fn fetch_merge_base(&self, _: &str, _: &str, _: &str) -> Result<String> {
                self.merge_base_result
                    .lock()
                    .await
                    .clone()
                    .map_err(anyhow::Error::msg)
            }

            async fn fetch_diff_signature(&self, _repo_slug: &str, base: &str, head: &str) -> Result<String> {
                self.diff_signature_calls
                    .lock()
                    .await
                    .push((base.to_owned(), head.to_owned()));
                let guard = self.diff_signature_results.lock().await;
                match guard.get(&(base.to_owned(), head.to_owned())) {
                    Some(Ok(sig)) => Ok(sig.clone()),
                    Some(Err(msg)) => Err(anyhow::anyhow!(msg.clone())),
                    None => Err(anyhow::anyhow!("unexpected base {base} for head {head}")),
                }
            }

            async fn fetch_compare_files_json(&self, _repo_slug: &str, base: &str, head: &str) -> Result<String> {
                let guard = self.compare_files_results.lock().await;
                match guard.get(&(base.to_owned(), head.to_owned())) {
                    Some(Ok(json)) => Ok(json.clone()),
                    Some(Err(msg)) => Err(anyhow::anyhow!(msg.clone())),
                    None => Err(anyhow::anyhow!(
                        "compare files lookup unsupported for {base}...{head}"
                    )),
                }
            }

            async fn fetch_is_ancestor(&self, _repo_slug: &str, base: &str, head: &str) -> Result<bool> {
                let guard = self.is_ancestor_results.lock().await;
                match guard.get(&(base.to_owned(), head.to_owned())) {
                    Some(Ok(val)) => Ok(*val),
                    Some(Err(msg)) => Err(anyhow::anyhow!(msg.clone())),
                    None => Err(anyhow::anyhow!("ancestry lookup unsupported for {base}...{head}")),
                }
            }

            async fn post_pr_comment(&self, pr_url: &str, body: &str) -> Result<()> {
                self.posted_comments
                    .lock()
                    .expect("posted_comments mutex poisoned")
                    .push((pr_url.to_owned(), body.to_owned()));
                Ok(())
            }

            async fn fetch_pr_title_and_body(&self, _repo_slug: &str, _pr_number: u64) -> Result<(String, String)> {
                let title_guard = self.title_result.lock().await;
                let title = match &*title_guard {
                    Ok(title) => title.clone(),
                    Err(msg) => return Err(anyhow::anyhow!(msg.clone())),
                };
                let body_guard = self.body_result.lock().await;
                let body = match &*body_guard {
                    Ok(body) => body.clone(),
                    Err(msg) => return Err(anyhow::anyhow!(msg.clone())),
                };
                Ok((title, body))
            }
        }
    };
}
