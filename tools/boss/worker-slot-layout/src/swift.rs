//! Swift declarations generated from the layout for the macOS app.

use crate::{BLOCKS, SlotPool, prose, regular_capacity};

/// The generated `WorkerSlotLayout.swift`.
///
/// # Panics
/// If a pool the app models as one range is split across several blocks.
pub fn declarations() -> String {
    let ranges = |pool, overflow| -> Vec<String> {
        BLOCKS
            .iter()
            .filter(|block| block.pool == pool && block.overflow == overflow)
            .map(|block| format!("{}...{}", block.first_slot, block.last_slot()))
            .collect()
    };
    let single = |pool, overflow| -> String {
        let found = ranges(pool, overflow);
        assert_eq!(
            found.len(),
            1,
            "the app models {pool:?} (overflow: {overflow}) as one range"
        );
        found.concat()
    };
    format!(
        r#"// Generated from tools/boss/worker-slot-layout. Do not edit.
enum WorkerSlotLayout {{
    static let mainSlotRanges: [ClosedRange<Int>] = [{main}]
    static let mainSlotCount = {main_count}
    static let overflowSlotRange: ClosedRange<Int> = {overflow}
    static let automationSlotRange: ClosedRange<Int> = {automation}
    static let reviewSlotRange: ClosedRange<Int> = {review}
    static let progressionSlotRange: ClosedRange<Int> = {progression}
    static let coordinatorReviewSlots = "{review_prose}"
    static let coordinatorSlotRanges = "{ranges_prose}"
    static let coordinatorOverflowLaunch = "{overflow_prose}"
}}
"#,
        main = ranges(SlotPool::Main, false).join(", "),
        main_count = regular_capacity(SlotPool::Main),
        overflow = single(SlotPool::Main, true),
        automation = single(SlotPool::Automation, false),
        review = single(SlotPool::Review, false),
        progression = single(SlotPool::Progression, false),
        review_prose = prose::review_slots(),
        ranges_prose = prose::slot_ranges(),
        overflow_prose = prose::overflow_launch(),
    )
}
