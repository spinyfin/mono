//! Deterministic PR collaborators for app proposal fixtures.
use std::sync::Arc;

use boss_engine_app_test_support::proposal_fakes::HeadRef;

/// [`boss_engine_completion::PrDetector`] stub returning one canned status for
/// every branch.
pub struct FixedPrDetector(pub boss_engine_completion::PrStatus);

#[async_trait::async_trait]
impl boss_engine_completion::PrDetector for FixedPrDetector {
    async fn detect_pr(
        &self,
        _repo_remote_url: &str,
        _expected_branch: &str,
    ) -> anyhow::Result<boss_engine_completion::PrStatus> {
        Ok(self.0.clone())
    }
}

/// [`boss_engine_completion::BranchVerifier`] stub whose `fetch_pr_head_ref`
/// answers a branch the test sets after it knows the execution id (the
/// server state — and so the verifier — exists before the execution does).
#[derive(Default)]
pub struct SettableHeadRefVerifier(pub Arc<HeadRef>);

impl SettableHeadRefVerifier {
    pub fn set_head_ref(&self, branch: &str) {
        self.0.set_head_ref(branch);
    }
}

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for SettableHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, _pr_number: u64) -> anyhow::Result<String> {
        self.0.head_ref()
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

/// Head ref per PR number, so one test can tell the origin PR from the new PR.
pub struct PerPrHeadRefVerifier(pub Arc<std::sync::Mutex<std::collections::HashMap<u64, String>>>);

#[async_trait::async_trait]
impl boss_engine_completion::BranchVerifier for PerPrHeadRefVerifier {
    async fn fetch_pr_head_ref(&self, _repo_slug: &str, pr_number: u64) -> anyhow::Result<String> {
        self.0
            .lock()
            .unwrap()
            .get(&pr_number)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no head ref for PR {pr_number}"))
    }
    async fn fetch_pr_head_oid(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_pr_head_oid_fresh(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("oid".into())
    }
    async fn fetch_diff_line_count(&self, _: &str, _: &str, _: &str) -> anyhow::Result<u64> {
        Ok(999)
    }
    async fn fetch_pr_base_ref(&self, _: &str, _: u64) -> anyhow::Result<String> {
        Ok("main".into())
    }
    async fn fetch_diff_signature(&self, _: &str, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("sig".into())
    }
    async fn fetch_pr_title_and_body(&self, _: &str, _: u64) -> anyhow::Result<(String, String)> {
        Ok((String::new(), String::new()))
    }
}

impl boss_work_db::PrStateChecker for PerPrHeadRefVerifier {
    fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
        Ok(boss_work_db::PrOpenState::Open)
    }
    fn inspect(&self, url: &str) -> anyhow::Result<boss_work_db::PrInspect> {
        let number = boss_github::pr_url::pr_number_from_url(url).unwrap();
        Ok(boss_work_db::PrInspect {
            open_state: boss_work_db::PrOpenState::Open,
            head_sha: None,
            head_ref_name: self.0.lock().unwrap().get(&number).cloned(),
        })
    }
}

/// Completion adapter for explicit empty-workspace evidence.
pub struct EmptyProposalWorkspace;
#[async_trait::async_trait]
impl boss_engine_completion::WorkspaceDiffVerifier for EmptyProposalWorkspace {
    async fn is_workspace_contribution_empty(&self, _path: &std::path::Path) -> anyhow::Result<bool> {
        Ok(true)
    }

    async fn workspace_holds_pushed_commit(&self, _path: &std::path::Path, _commit_sha: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}
