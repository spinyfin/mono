use crate::FeatureFlagSpec;

pub const RANK: u32 = 1006;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "bounded_tool_hang_probe",
    description: "Ask silent workers about open tool calls: record a call the transcript shows moved to the background as yielded, ask about a foreground call after two silent hours, and never interrupt or recover a worker with an open call. Off restores unbounded in-flight silence; only calls already moved to the background stay protected from recovery.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
