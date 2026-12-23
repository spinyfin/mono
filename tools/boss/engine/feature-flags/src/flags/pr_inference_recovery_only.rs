use crate::FeatureFlagSpec;

/// Immediately after the terminal protocol it constrains.
pub const RANK: u32 = 222;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "pr_inference_recovery_only",
    description: "With worker_terminal_protocol, permit PR-state discovery to complete a run only as \
         attributed recovery: a confirmed dead worker, a restart/outage reconciliation that found no \
         surviving worker, or the stable-idle unanswered-declaration backstop. Active or \
         liveness-unknown runs keep their declaration requirement even when the bound PR is merged, \
         queued, or conflict-cleared. Off restores the previous inference decisions while retaining \
         validation. Effective only under worker_terminal_protocol.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn defaults_on_and_is_effective_only_with_the_terminal_protocol() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled("pr_inference_recovery_only"));
        assert!(store.worker_terminal_policy().inference_recovery_only);

        store.set("pr_inference_recovery_only", false).unwrap();
        assert!(!store.worker_terminal_policy().inference_recovery_only);
        store.set("pr_inference_recovery_only", true).unwrap();
        assert!(store.worker_terminal_policy().inference_recovery_only);

        store.set("worker_terminal_protocol", false).unwrap();
        assert!(
            !store.worker_terminal_policy().inference_recovery_only,
            "the master rollback switch restores legacy inference regardless of this flag"
        );
    }
}
