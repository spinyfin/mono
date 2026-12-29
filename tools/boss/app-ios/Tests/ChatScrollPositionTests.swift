import XCTest

@testable import BossIOS

final class ChatScrollPositionTests: XCTestCase {
    func testInitialAndFollowingReaderStayAtEndAsReplyGrows() {
        var policy = ChatScrollPositionPolicy()
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 0, oldHeight: 0, newHeight: 2000, viewportHeight: 600), 1400)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 1400, oldHeight: 2000, newHeight: 2400, viewportHeight: 600), 1800)
    }

    func testArrivalsAndStreamingCannotPullReaderBackToBottom() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 450, contentHeight: 2000, viewportHeight: 600)
        for height in [2100.0, 2800, 12000] {
            XCTAssertEqual(policy.offsetAfterLayout(
                offset: 450, oldHeight: 2000, newHeight: height, viewportHeight: 600), 450)
        }
        XCTAssertFalse(policy.followsTail)
    }

    func testOnlyInsertingBeforeExistingRowsCountsAsHistoryPrepend() {
        XCTAssertTrue(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["earlier", "old"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: nil, rowIDs: ["first"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["old", "new"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["replacement"]))
    }

    func testPlaceholderReplacementAnchorsOnFirstSurvivingRow() {
        XCTAssertTrue(ChatScrollPositionPolicy.prependedHistory(
            previousRowIDs: ["unloaded-agent/session", "old"],
            rowIDs: ["real-agent", "old"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(
            previousRowIDs: ["unloaded-agent/session", "old"],
            rowIDs: ["old"]))
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 137, contentHeight: 2000, viewportHeight: 600)
        policy.contentChanged(
            previousRowIDs: ["unloaded-agent/session", "old"],
            rowIDs: ["real-agent", "old"],
            previousPendingCount: 0, pendingCount: 0)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 137, oldHeight: 2000, newHeight: 2400, viewportHeight: 600), 537)
    }

    func testPrependingHistoryPreservesPixelWithinVisibleMessage() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 137, contentHeight: 2000, viewportHeight: 600)
        policy.contentChanged(
            previousRowIDs: ["old"], rowIDs: ["earlier", "old"],
            previousPendingCount: 0, pendingCount: 0)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 137, oldHeight: 2000, newHeight: 7000, viewportHeight: 600), 5137)
    }

    func testReturningToEndOrSendingResumesFollowing() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 100, contentHeight: 2000, viewportHeight: 600)
        policy.readerMoved(offset: 1400, contentHeight: 2000, viewportHeight: 600)
        XCTAssertTrue(policy.followsTail)
        policy.readerMoved(offset: 100, contentHeight: 2000, viewportHeight: 600)
        policy.sentMessage()
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 100, oldHeight: 2000, newHeight: 2200, viewportHeight: 600), 1600)
    }

    func testResumeActionFollowsNewestMessage() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 25, contentHeight: 4000, viewportHeight: 600)
        policy.resumeFollowing()
        XCTAssertTrue(policy.followsTail)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 25, oldHeight: 4000, newHeight: 4600, viewportHeight: 600), 4000)
    }

    func testSendStartsFollowingAndRealRowReplacesPendingWithoutDroppingIt() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 100, contentHeight: 2000, viewportHeight: 600)
        policy.contentChanged(
            previousRowIDs: ["old"], rowIDs: ["old"],
            previousPendingCount: 0, pendingCount: 1)
        XCTAssertTrue(policy.followsTail)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 100, oldHeight: 2000, newHeight: 2000, viewportHeight: 600), 1400)

        policy.contentChanged(
            previousRowIDs: ["old"], rowIDs: ["old", "real"],
            previousPendingCount: 1, pendingCount: 0)
        XCTAssertTrue(policy.followsTail)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 1400, oldHeight: 2000, newHeight: 2200, viewportHeight: 600), 1600)
    }

    func testKeyboardShrinksAndGrowsViewport() {
        var following = ChatScrollPositionPolicy()
        XCTAssertEqual(following.offsetAfterLayout(
            offset: 1400, oldHeight: 2000, newHeight: 2000, viewportHeight: 300), 1700)
        XCTAssertEqual(following.offsetAfterLayout(
            offset: 1700, oldHeight: 2000, newHeight: 2000, viewportHeight: 600), 1400)

        var reading = ChatScrollPositionPolicy()
        reading.readerMoved(offset: 450, contentHeight: 2000, viewportHeight: 600)
        XCTAssertEqual(reading.offsetAfterLayout(
            offset: 450, oldHeight: 2000, newHeight: 2000, viewportHeight: 300), 450)
        XCTAssertEqual(reading.offsetAfterLayout(
            offset: 450, oldHeight: 2000, newHeight: 2000, viewportHeight: 600), 450)
        XCTAssertFalse(reading.followsTail)
    }

    func testSmallUpwardDragStopsFollowingBeforeContentGrows() {
        var policy = ChatScrollPositionPolicy()
        policy.readerDragged(offset: 1399, startingAt: 1400)
        XCTAssertFalse(policy.followsTail)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 1399, oldHeight: 2000, newHeight: 2600, viewportHeight: 600), 1399)
        policy.readerSettled(
            offset: 2000, startingAt: 1400, contentHeight: 2600, viewportHeight: 600)
        XCTAssertTrue(policy.followsTail)
    }

    func testStatusBarScrollToTopStopsFollowing() {
        var policy = ChatScrollPositionPolicy()
        policy.statusBarScrollToTop()
        XCTAssertFalse(policy.followsTail)
    }

    func testShrinkingAndShortContentClampToScrollableRange() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 900, contentHeight: 3000, viewportHeight: 600)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 900, oldHeight: 3000, newHeight: 400, viewportHeight: 600), 0)
    }

    func testPrependStaysPendingUntilNewHeightArrives() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 137, contentHeight: 2000, viewportHeight: 600)
        policy.contentChanged(
            previousRowIDs: ["old"], rowIDs: ["earlier", "old"],
            previousPendingCount: 0, pendingCount: 0)
        // First layout still has the old height.
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 137, oldHeight: 2000, newHeight: 2000, viewportHeight: 600), 137)
        XCTAssertTrue(policy.historyWasPrepended)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 137, oldHeight: 2000, newHeight: 7000, viewportHeight: 600), 5137)
        XCTAssertFalse(policy.historyWasPrepended)
    }

    func testPrependDeltaIsAvailableWhileReaderIsScrolling() {
        var policy = ChatScrollPositionPolicy()
        policy.readerDragged(offset: 90, startingAt: 140)
        policy.contentChanged(
            previousRowIDs: ["old"], rowIDs: ["earlier", "old"],
            previousPendingCount: 0, pendingCount: 0)
        XCTAssertEqual(policy.takePrependDelta(oldHeight: 2000, newHeight: 2000), 0)
        XCTAssertEqual(policy.takePrependDelta(oldHeight: 2000, newHeight: 5000), 3000)
        XCTAssertEqual(policy.takePrependDelta(oldHeight: 5000, newHeight: 5200), 0)
    }

    func testSettlingNearEndResumesFollowingAfterDownwardGesture() {
        var policy = ChatScrollPositionPolicy()
        policy.readerDragged(offset: 1380, startingAt: 1300)
        policy.readerSettled(
            offset: 1380, startingAt: 1300, contentHeight: 2000, viewportHeight: 600)
        XCTAssertTrue(policy.followsTail)
        policy.readerDragged(offset: 1000, startingAt: 1380)
        policy.readerSettled(
            offset: 1300, startingAt: 1380, contentHeight: 2000, viewportHeight: 600)
        XCTAssertFalse(policy.followsTail)
    }

    func testShortUpwardDragFromEndDoesNotResumeFollowing() {
        var policy = ChatScrollPositionPolicy()
        policy.readerDragged(offset: 1380, startingAt: 1400)
        XCTAssertFalse(policy.followsTail)
        policy.readerSettled(
            offset: 1380, startingAt: 1400, contentHeight: 2000, viewportHeight: 600)
        XCTAssertFalse(policy.followsTail)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 1380, oldHeight: 2000, newHeight: 2000, viewportHeight: 600), 1380)
    }
}
