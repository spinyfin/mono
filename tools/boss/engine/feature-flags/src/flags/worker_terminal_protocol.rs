use crate::{FeatureFlagSpec, FeatureFlagsStore};

pub const RANK: u32 = 221;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_terminal_protocol",
    description: "Teach publication, head verification, pr-created reporting and done last through one shared worker directive. Enable PR proposal consumption and terminal declaration acceptance together, overriding legacy seam settings. Turn off to restore instructions and consumers selected by worker_proposals, pr_created_proposals_seam and run_done_proposals_seam; their persisted overrides are retained.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

/// One snapshot for completion teaching, PR consumption and terminal acceptance.
/// The protocol switch overrides stale legacy seam settings without rewriting them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerTerminalPolicy {
    pub normal_instructions: bool,
    pub pr_created: bool,
    pub run_done: bool,
    pub proposal_only_pr_reports: bool,
    /// PR discovery may finish a run only through explicit recovery.
    pub inference_recovery_only: bool,
}

impl FeatureFlagsStore {
    /// Resolve all terminal gates under one lock, including the rollback policy.
    pub fn worker_terminal_policy(&self) -> WorkerTerminalPolicy {
        let inner = self.inner.lock().expect("feature-flags lock poisoned");
        let enabled = |name: &str| {
            self.flag_specs()
                .iter()
                .find(|spec| spec.name == name)
                .is_some_and(|spec| inner.overrides.get(name).copied().unwrap_or(spec.default_enabled))
        };
        let normal_instructions = enabled("worker_terminal_protocol");
        let legacy = enabled("worker_proposals");
        WorkerTerminalPolicy {
            normal_instructions,
            proposal_only_pr_reports: normal_instructions && enabled("proposal_only_pr_reports"),
            pr_created: normal_instructions || (legacy && enabled("pr_created_proposals_seam")),
            run_done: normal_instructions || (legacy && enabled("run_done_proposals_seam")),
            inference_recovery_only: normal_instructions && enabled("pr_inference_recovery_only"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FeatureFlagsStore, WorkerTerminalPolicy};

    #[test]
    fn terminal_policy_survives_restart_and_restores_every_legacy_combination() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flags.toml");
        let store = FeatureFlagsStore::new(path.clone());
        store.load().unwrap();
        assert_eq!(
            store.worker_terminal_policy(),
            WorkerTerminalPolicy {
                normal_instructions: true,
                proposal_only_pr_reports: true,
                pr_created: true,
                run_done: true,
                inference_recovery_only: true,
            }
        );
        // Persist every mixed legacy setting, then load a fresh engine store.
        for master in [false, true] {
            for pr in [false, true] {
                for done in [false, true] {
                    store.set("worker_proposals", master).unwrap();
                    store.set("pr_created_proposals_seam", pr).unwrap();
                    store.set("run_done_proposals_seam", done).unwrap();
                    for normal in [false, true] {
                        store.set("worker_terminal_protocol", normal).unwrap();
                        let restored = FeatureFlagsStore::new(path.clone());
                        restored.load().unwrap();
                        assert_eq!(
                            restored.worker_terminal_policy(),
                            WorkerTerminalPolicy {
                                normal_instructions: normal,
                                proposal_only_pr_reports: normal,
                                pr_created: normal || (master && pr),
                                run_done: normal || (master && done),
                                inference_recovery_only: normal,
                            }
                        );
                        assert_eq!(restored.get("worker_proposals"), Some(master));
                        assert_eq!(restored.get("pr_created_proposals_seam"), Some(pr));
                        assert_eq!(restored.get("run_done_proposals_seam"), Some(done));
                    }
                }
            }
        }
    }

    #[test]
    fn reader_rollback_survives_restart_without_disabling_proposals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flags.toml");
        let store = FeatureFlagsStore::new(path.clone());
        store.load().unwrap();
        for enabled in [false, true] {
            store.set("proposal_only_pr_reports", enabled).unwrap();
            let restored = FeatureFlagsStore::new(path.clone());
            restored.load().unwrap();
            let policy = restored.worker_terminal_policy();
            assert_eq!(policy.proposal_only_pr_reports, enabled);
            assert!(policy.pr_created && policy.run_done && policy.normal_instructions);
        }
        store.set("worker_terminal_protocol", false).unwrap();
        assert!(!store.worker_terminal_policy().proposal_only_pr_reports);
    }
}
