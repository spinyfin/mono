use crate::FeatureFlagSpec;

pub const RANK: u32 = 230;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "worker_rpc_tier",
    description: "Enforce the worker RPC tier on the engine's frontend socket (design: \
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
             regardless of this flag.",
    category: "worker-isolation",
    default_enabled: false,
    capability_id: None,
};
