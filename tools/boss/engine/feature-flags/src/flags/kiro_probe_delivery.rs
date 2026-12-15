use crate::FeatureFlagSpec;

pub const KIRO_PROBE_DELIVERY_FLAG: &str = "kiro_probe_delivery";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: KIRO_PROBE_DELIVERY_FLAG,
    description: "Deliver probes, nudges, and typed input directly to idle Kiro workers without sending Escape, reconcile prompt admissions by native transcript offsets and completed hook records, acknowledge empty or hook-refused unadmitted prompts after error turn ends during retry/cancellation, normalize Kiro composer paste text before digest authorization, and fail unrecoverable sends terminally instead of leaving them queued. Off restores the prior interrupt-always and hook-count behaviour.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
