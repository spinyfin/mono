use crate::FeatureFlagSpec;

pub const RANK: u32 = 1001;
pub const RECONCILE_FINAL_COST_CAPTURE_FLAG: &str = "reconcile_final_cost_capture";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: RECONCILE_FINAL_COST_CAPTURE_FLAG,
    description: "Capture final on-disk transcript usage before driver teardown on orphan and reconcile recovery sweeps (dead-pid, liveness, transient-recovery, host-reconcile, spawn-ack, cube-lease heartbeat, and progression-timeout). Off skips final cost capture on those recovery paths and continues teardown and release directly.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
