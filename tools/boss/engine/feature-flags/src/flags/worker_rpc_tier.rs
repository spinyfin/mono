use crate::{
    ApplicableDrivers, EXPERIMENT_FLAG_CATEGORY, ExperimentFocus, ExperimentSpec, FeatureFlagSpec, QualificationSource,
};

const KEY: &str = "worker_rpc_tier";
pub const RANK: u32 = 230;
pub const EXPERIMENT_PRIORITY: u32 = 220;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KEY,
    description: "Experiment `worker_rpc_tier` (no lane and no split flag, so it applies to everything while on). \
             Enforce the worker RPC tier on the engine's frontend socket (design: \
             worker-proposal-api-replace-fragile-worker-to-engine-seams.md, task 3). A connection whose \
             socket peer descends from a registered worker pane shell is classified `RpcTier::Worker` and \
             confined to the worker verb policy: taxonomy reads, `SubmitProposal`/`ListProposals`, and the \
             sanctioned telemetry verbs are allowed; mutating taxonomy verbs and everything \
             coordinator-shaped are refused with a typed `WorkerTierDenied` naming the `boss propose` verb \
             to use instead. Execution and run rows returned to workers are field-sanitized. Until this \
             flag is on, the mediation policy is enforced only by prompt text — `boss task update` from a \
             worker shell executes at `RpcTier::User`, unconditionally allowed. DEFAULT OFF: enabling it \
             newly denies any script or human debugging session that runs a mutating verb from inside a \
             worker pane. Kill switch: set false to return ordinary worker connections to `RpcTier::User` \
             without a rebuild. Progression connections always enforce their tier policy and sanitization, \
             regardless of this flag. Has no effect while \
             `token_experiments` is off.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    description: "Treatment enforces the worker RPC tier on ordinary worker connections; without it they stay at the user tier. Not a token-cost trial.",
    key: KEY,
    lane: None,
    requires: &[],
    splits: false,
    focus: ExperimentFocus {
        primary_stage: "filed_work",
        applicable_drivers: ApplicableDrivers::All,
        guardrail: None,
        qualification_source: QualificationSource::PrimaryStage,
        run_predicate: None,
    },
};

#[cfg(test)]
mod tests {
    use crate::*;

    #[test]
    fn worker_rpc_tier_runs_only_while_it_and_the_master_switch_are_on() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&tmp);
        let key = ExperimentKey::WORKER_RPC_TIER.as_str();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);

        store.set(key, true).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::All);

        store.set(TOKEN_EXPERIMENTS_FLAG, false).unwrap();
        assert_eq!(store.experiment_state(key), ExperimentState::Off);
    }
}
