// Feature flag `run_budget_alarm`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 30;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "run_budget_alarm",
    description: "File a one-time `run_budget_overrun` attention item per execution when a live \
         run passes 25 million tokens or 150 rounds, read from the tailed cost snapshot. \
         Informational signal only — never stops the worker. DEFAULT ON; set false as a kill \
         switch to disable budget-alarm checks immediately.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
