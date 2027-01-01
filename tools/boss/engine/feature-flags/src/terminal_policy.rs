//! Terminal-declaration policy for worker runs.
//!
//! Worker instructions and terminal proposal consumers are always enabled.
//! PR-report authority and recovery inference retain independent controls.

use crate::FeatureFlagsStore;

/// One snapshot for completion teaching, PR consumption and terminal acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerTerminalPolicy {
    pub normal_instructions: bool,
    pub proposal_only_pr_reports: bool,
    /// PR discovery may finish a run only through explicit recovery.
    pub inference_recovery_only: bool,
}

impl FeatureFlagsStore {
    /// Resolve all terminal gates under one lock.
    ///
    /// Instructions, PR consumption and run-done acceptance are permanent,
    /// independent of persisted legacy seam overrides.
    pub fn worker_terminal_policy(&self) -> WorkerTerminalPolicy {
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        let enabled = |name: &str| {
            self.flags
                .iter()
                .find(|spec| spec.name == name)
                .is_some_and(|spec| inner.overrides.get(name).copied().unwrap_or(spec.default_enabled))
        };
        WorkerTerminalPolicy {
            normal_instructions: true,
            proposal_only_pr_reports: enabled("proposal_only_pr_reports"),
            inference_recovery_only: enabled("pr_inference_recovery_only"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FeatureFlagsStore, WorkerTerminalPolicy};

    #[test]
    fn terminal_policy_keeps_proposal_consumers_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flags.toml");
        let store = FeatureFlagsStore::new(path.clone());
        store.load().unwrap();
        for name in [
            "worker_proposals",
            "pr_created_proposals_seam",
            "run_done_proposals_seam",
        ] {
            store.set(name, false).unwrap();
        }
        assert_eq!(
            store.worker_terminal_policy(),
            WorkerTerminalPolicy {
                normal_instructions: true,
                proposal_only_pr_reports: true,
                inference_recovery_only: true,
            }
        );
        for enabled in [false, true] {
            store.set("proposal_only_pr_reports", enabled).unwrap();
            store.set("pr_inference_recovery_only", enabled).unwrap();
            let restored = FeatureFlagsStore::new(path.clone());
            restored.load().unwrap();
            assert_eq!(
                restored.worker_terminal_policy(),
                WorkerTerminalPolicy {
                    normal_instructions: true,
                    proposal_only_pr_reports: enabled,
                    inference_recovery_only: enabled,
                }
            );
        }
    }
}
