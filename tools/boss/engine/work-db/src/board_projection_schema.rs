//! Bounded, transactionally ordered board input changes. The schema baseline
//! creates the journal and its triggers. The journal is a recovery aid, not
//! an event bus: readers that miss its retained window rebuild once from a
//! consistent snapshot. Run inputs reuse the exhaustive runtime epochs rather
//! than duplicate run triggers.
pub const JOURNAL_LIMIT: u64 = 4096;
