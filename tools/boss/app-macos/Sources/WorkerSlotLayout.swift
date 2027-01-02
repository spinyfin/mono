// Generated from tools/boss/worker-slot-layout. Do not edit.
enum WorkerSlotLayout {
    static let mainSlotRanges: [ClosedRange<Int>] = [1...16, 45...60, 69...136]
    static let mainSlotCount = 100
    static let overflowSlotRange: ClosedRange<Int> = 61...68
    static let automationSlotRange: ClosedRange<Int> = 17...24
    static let reviewSlotRange: ClosedRange<Int> = 25...40
    static let progressionSlotRange: ClosedRange<Int> = 41...44
    static let coordinatorReviewSlots = "25–40"
    static let coordinatorSlotRanges = "interactive 1–16, 45–60 and 69–136 (100 slots, main workers 1–32 and 41–108), automation 17–24, review 25–40, progression 41–44"
    static let coordinatorOverflowLaunch = "uses up to eight main-pool overflow slots (61–68) when regular slots are full. A ninth overflow launch fails with a limit error."
}
