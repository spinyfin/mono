import XCTest

@testable import BossIOS

final class ChatScrollPositionTests: XCTestCase {
    func testInitialAndFollowingReaderStayAtEndAsReplyGrows() {
        let policy = ChatScrollPositionPolicy()
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 0, oldHeight: 0, newHeight: 2000, viewportHeight: 600, prepended: false), 1400)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 1400, oldHeight: 2000, newHeight: 2400, viewportHeight: 600, prepended: false), 1800)
    }

    func testArrivalsAndStreamingCannotPullReaderBackToBottom() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 450, contentHeight: 2000, viewportHeight: 600)
        for height in [2100.0, 2800, 12000] {
            XCTAssertEqual(policy.offsetAfterLayout(
                offset: 450, oldHeight: 2000, newHeight: height, viewportHeight: 600, prepended: false), 450)
        }
        XCTAssertFalse(policy.followsTail)
    }

    func testOnlyInsertingBeforeExistingRowsCountsAsHistoryPrepend() {
        XCTAssertTrue(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["earlier", "old"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: nil, rowIDs: ["first"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["old", "new"]))
        XCTAssertFalse(ChatScrollPositionPolicy.prependedHistory(previousFirst: "old", rowIDs: ["replacement"]))
    }

    func testPrependingHistoryPreservesPixelWithinVisibleMessage() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 137, contentHeight: 2000, viewportHeight: 600)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 137, oldHeight: 2000, newHeight: 7000, viewportHeight: 600, prepended: true), 5137)
    }

    func testReturningToEndOrSendingResumesFollowing() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 100, contentHeight: 2000, viewportHeight: 600)
        policy.readerMoved(offset: 1400, contentHeight: 2000, viewportHeight: 600)
        XCTAssertTrue(policy.followsTail)
        policy.readerMoved(offset: 100, contentHeight: 2000, viewportHeight: 600)
        policy.sentMessage()
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 100, oldHeight: 2000, newHeight: 2200, viewportHeight: 600, prepended: false), 1600)
    }

    func testShrinkingAndShortContentClampToScrollableRange() {
        var policy = ChatScrollPositionPolicy()
        policy.readerMoved(offset: 900, contentHeight: 3000, viewportHeight: 600)
        XCTAssertEqual(policy.offsetAfterLayout(
            offset: 900, oldHeight: 3000, newHeight: 400, viewportHeight: 600, prepended: false), 0)
    }
}
