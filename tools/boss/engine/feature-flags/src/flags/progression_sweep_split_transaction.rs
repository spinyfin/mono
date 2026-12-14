use crate::FeatureFlagSpec;

pub const PROGRESSION_SWEEP_SPLIT_TRANSACTION_FLAG: &str = "progression_sweep_split_transaction";
pub const RANK: u32 = 241;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: PROGRESSION_SWEEP_SPLIT_TRANSACTION_FLAG,
    description: "Read each progression sweep pass's candidates on an independent connection, outside the \
             write lock, then re-check those items by id inside a short write transaction before minting \
             their runs. Turn off to go back to evaluating the whole candidate predicate inside the minting \
             transaction, which holds the database writer lock (and every other writer) for that whole \
             evaluation.",
    category: "progression",
    default_enabled: true,
    capability_id: None,
};
