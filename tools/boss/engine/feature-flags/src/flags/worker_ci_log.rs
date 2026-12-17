// Feature flag `worker_ci_log`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the worker CI log read flag.
pub const WORKER_CI_LOG_FLAG: &str = "worker_ci_log";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1042;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_CI_LOG_FLAG,
    description: "Let worker sessions read the failing CI job log of their own PR with \
         `boss ci log --pr <N>`, through the engine's Buildkite access. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set worker_ci_log false` to refuse \
         worker reads without a code change or DB edit; `bossctl ci log` is unaffected.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::tests::make_store;

    #[test]
    fn defaults_on_and_can_be_disabled() {
        let dir = TempDir::new().unwrap();
        let store = make_store(&dir);
        assert!(store.is_enabled(WORKER_CI_LOG_FLAG));
        store.set(WORKER_CI_LOG_FLAG, false).unwrap();
        assert!(!store.is_enabled(WORKER_CI_LOG_FLAG));
    }
}
