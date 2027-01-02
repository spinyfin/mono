// Feature flag `codex_sandbox_enforced`. See the crate README, "Adding a flag".

use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, QualificationSource,
};

const KEY: &str = "codex_sandbox_enforced";
/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 200;
pub const EXPERIMENT_PRIORITY: u32 = 210;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KEY,
    description: "Experiment `codex_sandbox_enforced` (no lane and no split flag, so it applies to every Codex launch \
         while on). Run Codex Standard/Triage/AnswerAgent workers under the OS-enforced `--sandbox \
         workspace-write` seatbelt instead of `--sandbox danger-full-access` (design: \
         codex-as-a-first-class-agent-driver.md). Codex's seatbelt template hardcodes a mach-service \
         allowlist that excludes LaunchServices, so `xcode-locator` fails with \
         kLSExecutableIncorrectFormat and every bazel build using apple_support's crosstool breaks \
         under it — this blocks Codex workers from building anything in mono. DEFAULT OFF: \
         danger-full-access puts Codex workers at the same no-OS-sandbox posture Claude workers have \
         always run at (advisory PATH_GUARD_SCRIPT PreToolUse hook remains either way). Reviewers are \
         unaffected by this flag: they receive no `--sandbox` at all (see \
         codex::codex_sandbox_for_worker_kind), and their read-only/no-publish mandate is enforced by \
         the reviewer_publish_guard PreToolUse hook. Enable to put the kernel-enforced \
         workspace-write fence back once the LaunchServices allowlist gap is fixed upstream. Has no effect while `token_experiments` is off.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment runs Codex Standard, Triage and AnswerAgent workers under the workspace-write sandbox; without it they run with danger-full-access. Not a token-cost trial.",
    key: KEY,
    lane: None,
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::Only(&["codex"]),
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn codex_sandbox_enforced_runs_only_while_it_and_the_master_switch_are_on() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&tmp);
        let key = ExperimentKey::CODEX_SANDBOX_ENFORCED.as_str();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);

        store.set(key, true).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::All);

        // The setting survives a reload from disk.
        let reloaded = crate::tests::make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(reloaded.experiment_state(key), ExperimentState::All);

        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
    }
}
