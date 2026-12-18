// Feature flag `spoke_driver_owned_hook_refusal`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the remote-host refusal of drivers with driver-owned hooks.
pub const SPOKE_DRIVER_OWNED_HOOK_REFUSAL_FLAG: &str = "spoke_driver_owned_hook_refusal";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 238;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: SPOKE_DRIVER_OWNED_HOOK_REFUSAL_FLAG,
    description: "On a remote host, refuse a spawn for a driver that installs its own progress \
         hooks (Grok, Antigravity) before provisioning its home, because the host cannot install \
         them. DEFAULT ON. Kill switch: set false with `bossctl flags set \
         spoke_driver_owned_hook_refusal false` to restore the previous behaviour, where the home \
         is provisioned first and the spawn is rejected afterwards. The remote host reads this \
         from its feature-flags replica, without a restart.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
