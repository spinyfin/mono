use crate::FeatureFlagSpec;

pub const COORDINATOR_INDEXED_SETTLE_FLAG: &str = "coordinator_indexed_settle";
pub const RANK: u32 = 465;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: COORDINATOR_INDEXED_SETTLE_FLAG,
    description: "Reconcile coordinator filings from open threads and changed filing inputs. DEFAULT ON. Disable to restore the full historical thread reconciliation query without restarting.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};
