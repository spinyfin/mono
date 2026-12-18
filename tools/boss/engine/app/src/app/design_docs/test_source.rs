use async_trait::async_trait;
use boss_engine_design_docs::GitHubTreeSource;
use boss_github::trees::TreeBlob;
use boss_github::trees::{BlobFetch, RepoTree, TreeApiError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
pub(super) const FLUNGE: &str = "git@github.com:brianduff/flunge.git";
pub(super) const PATH: &str = "docs/a.md";
pub(super) const GIT_REF: &str = "main";

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct FakeSource {
    pub(super) blob: StdMutex<String>,
    pub(super) blob_etag: StdMutex<Option<String>>,
    pub(super) blob_calls: AtomicUsize,
    pub(super) blob_error: StdMutex<Option<TreeApiError>>,
    pub(super) blob_not_modified: StdMutex<bool>,
    pub(super) blob_error_script: StdMutex<Vec<TreeApiError>>,
}

impl FakeSource {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            blob: StdMutex::new("# doc".to_owned()),
            ..Default::default()
        })
    }
}

#[async_trait]
impl GitHubTreeSource for FakeSource {
    async fn default_branch(&self, _owner: &str, _repo: &str) -> Result<String, TreeApiError> {
        Ok("main".to_owned())
    }

    async fn head_sha(&self, _owner: &str, _repo: &str, _git_ref: &str) -> Result<String, TreeApiError> {
        Ok("sha1".to_owned())
    }

    async fn markdown_tree(&self, _owner: &str, _repo: &str, sha: &str) -> Result<RepoTree, TreeApiError> {
        Ok(RepoTree {
            sha: sha.to_owned(),
            blobs: vec![TreeBlob {
                path: PATH.to_owned(),
                size: Some(10),
            }],
            truncated: false,
        })
    }

    async fn fetch_blob(
        &self,
        _owner: &str,
        _repo: &str,
        _path: &str,
        _git_ref: &str,
        etag: Option<&str>,
    ) -> Result<BlobFetch, TreeApiError> {
        // Yield so overlapping handlers interleave instead of
        // running a whole retry budget in one poll.
        tokio::task::yield_now().await;
        self.blob_calls.fetch_add(1, Ordering::SeqCst);
        {
            let mut script = self.blob_error_script.lock().unwrap();
            if !script.is_empty() {
                return Err(script.remove(0));
            }
        }
        if let Some(err) = self.blob_error.lock().unwrap().clone() {
            return Err(err);
        }
        if etag.is_some() && *self.blob_not_modified.lock().unwrap() {
            return Ok(BlobFetch::NotModified {
                rate_limit_remaining: Some(4999),
            });
        }
        Ok(BlobFetch::Content {
            text: self.blob.lock().unwrap().clone(),
            etag: self.blob_etag.lock().unwrap().clone(),
            rate_limit_remaining: Some(4998),
        })
    }
}

/// Delegates to [`FakeSource`] but parks every blob fetch until released,
/// modelling a slow document source.
pub(super) struct GatedSource {
    pub(super) inner: Arc<FakeSource>,
    pub(super) gate: Arc<tokio::sync::Semaphore>,
    pub(super) started: AtomicUsize,
}

#[async_trait]
impl GitHubTreeSource for GatedSource {
    async fn default_branch(&self, owner: &str, repo: &str) -> Result<String, TreeApiError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        self.inner.default_branch(owner, repo).await
    }

    async fn head_sha(&self, owner: &str, repo: &str, git_ref: &str) -> Result<String, TreeApiError> {
        if git_ref == "HEAD" {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
        }
        self.inner.head_sha(owner, repo, git_ref).await
    }

    async fn markdown_tree(&self, owner: &str, repo: &str, sha: &str) -> Result<RepoTree, TreeApiError> {
        self.inner.markdown_tree(owner, repo, sha).await
    }

    async fn fetch_blob(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        git_ref: &str,
        etag: Option<&str>,
    ) -> Result<BlobFetch, TreeApiError> {
        if path != boss_protocol::COORDINATOR_GUIDANCE_PATH {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.gate.acquire().await.unwrap().forget();
        }
        self.inner.fetch_blob(owner, repo, path, git_ref, etag).await
    }
}
