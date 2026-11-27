// Feature flag `driver_quota_background_sample`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; after remaining central experiment flags.
pub const RANK: u32 = 530;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "driver_quota_background_sample",
    description: "Sample provider quota on a 15-minute background cycle and persist every probe \
         outcome into driver_quota_snapshots. Enabled only for drivers whose probes spend no \
         model tokens (claude local /usage, Codex account/rateLimits/read, Grok billing HTTPS, \
         agy --print /usage). App-driven Preferences probes still persist when this is off. \
         DEFAULT ON: observation-only, changes no run. Kill switch: set false to stop the \
         background cycle; retained rows stay until the 30-day prune.",
    category: "quota",
    default_enabled: true,
    capability_id: None,
};
