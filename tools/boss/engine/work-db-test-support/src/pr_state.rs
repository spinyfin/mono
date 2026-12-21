//! Test doubles for [`boss_work_db::PrStateChecker`].

use std::collections::HashMap;

use anyhow::Result;
use boss_work_db::{PrBaseVerdict, PrInspect, PrOpenState, PrStateChecker};

/// Test double: returns a preset state for known PR URLs.
#[derive(Clone)]
pub struct FakePrStateChecker {
    pub base: PrBaseVerdict,
    pub states: HashMap<String, PrOpenState>,
    pub default: PrOpenState,
    pub head_sha: Option<String>,
    pub head_ref_name: Option<String>,
}

impl FakePrStateChecker {
    pub fn always(state: PrOpenState) -> Self {
        Self {
            base: PrBaseVerdict::NotChecked,
            states: HashMap::new(),
            default: state,
            head_sha: None,
            head_ref_name: None,
        }
    }

    pub fn with_base(mut self, verdict: PrBaseVerdict) -> Self {
        self.base = verdict;
        self
    }

    pub fn with(mut self, url: &str, state: PrOpenState) -> Self {
        self.states.insert(url.to_owned(), state);
        self
    }

    pub fn with_head_sha(mut self, sha: impl Into<String>) -> Self {
        self.head_sha = Some(sha.into());
        self
    }

    pub fn with_head_ref_name(mut self, name: impl Into<String>) -> Self {
        self.head_ref_name = Some(name.into());
        self
    }
}

impl PrStateChecker for FakePrStateChecker {
    fn base_verdict(&self, _pr_url: &str) -> Result<PrBaseVerdict> {
        Ok(self.base.clone())
    }

    fn check(&self, pr_url: &str) -> Result<PrOpenState> {
        Ok(self.states.get(pr_url).cloned().unwrap_or(self.default.clone()))
    }

    fn inspect(&self, pr_url: &str) -> Result<PrInspect> {
        Ok(PrInspect {
            open_state: self.check(pr_url)?,
            head_sha: self.head_sha.clone(),
            head_ref_name: self.head_ref_name.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_checker_returns_overrides_and_inspect_fields() {
        let checker = FakePrStateChecker::always(PrOpenState::Open)
            .with("https://github.com/o/r/pull/2", PrOpenState::Merged)
            .with_base(PrBaseVerdict::DefaultBranch)
            .with_head_sha("deadbeef")
            .with_head_ref_name("feature/test");

        assert_eq!(
            checker.check("https://github.com/o/r/pull/1").unwrap(),
            PrOpenState::Open
        );
        assert_eq!(
            checker.check("https://github.com/o/r/pull/2").unwrap(),
            PrOpenState::Merged
        );
        assert_eq!(
            checker.base_verdict("https://github.com/o/r/pull/1").unwrap(),
            PrBaseVerdict::DefaultBranch
        );
        assert_eq!(
            checker.inspect("https://github.com/o/r/pull/2").unwrap(),
            PrInspect {
                open_state: PrOpenState::Merged,
                head_sha: Some("deadbeef".to_owned()),
                head_ref_name: Some("feature/test".to_owned()),
            }
        );
    }
}
