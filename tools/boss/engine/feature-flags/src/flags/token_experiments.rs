use crate::*;

/// Master switch for every experiment. Off resolves every experiment to
/// off at once; the experiments' own flags are left as they were.
pub const TOKEN_EXPERIMENTS_FLAG: &str = "token_experiments";

pub const RANK: u32 = 270;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
            name: TOKEN_EXPERIMENTS_FLAG,
            description: "Master switch for the token-consumption experiments (tools/boss/docs/token-experiments.md). \
             Each experiment is its own pair of flags in this category: `<key>` starts it (off by default) and \
             `<key>_ab_split` chooses between half of PR families (on, the default) and all of them. While this \
             switch is off every experiment resolves to off at once: new launches get the behaviour they had before \
             the experiments existed and nothing is recorded for them. A worker that is already running keeps the \
             brief and launch options it started with. DEFAULT ON, which changes nothing by itself because every \
             experiment ships off; set false to stop all of them with one click.",
            category: EXPERIMENT_FLAG_CATEGORY,
            default_enabled: true,
            capability_id: None,
        };
