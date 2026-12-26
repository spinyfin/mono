import BossChatPresentation
import BossClientKit
import BossClientProtocol
import XCTest

@testable import BossIOS

final class ChatLargeMessageTests: XCTestCase {
    private let long = String(repeating: "context ", count: 2200)

    func testOnlyLongNonConversationalMessagesCollapse() {
        XCTAssertNotNil(ChatLargeMessage(role: .engine, text: long))
        XCTAssertNotNil(ChatLargeMessage(role: .peer, text: long))
        XCTAssertNotNil(ChatLargeMessage(role: .unspecified, text: long))
        XCTAssertNotNil(ChatLargeMessage(role: .UNRECOGNIZED(99), text: long))
        XCTAssertNil(ChatLargeMessage(role: .engine, text: "Session started"))
        XCTAssertNil(ChatLargeMessage(role: .user, text: long))
        XCTAssertNil(ChatLargeMessage(role: .coordinator, text: long))
    }

    func testSenderIdentityIsPreservedForEnginePeerAndUnknownRoles() {
        XCTAssertEqual(ChatMessageRow(role: .engine, text: long).author, "Engine")
        XCTAssertEqual(ChatMessageRow(role: .peer, text: long, sender: "Research agent").author, "Research agent")
        XCTAssertEqual(ChatMessageRow(role: .peer, text: long).author, "Another agent")
        XCTAssertEqual(ChatMessageRow(role: .unspecified, text: long).author, "Unknown sender")
        XCTAssertEqual(ChatMessageRow(role: .UNRECOGNIZED(99), text: long).author, "Unknown sender")
    }

    func testSharedThresholdBoundariesAndUnicode() {
        XCTAssertFalse(ChatMessageSize.isLarge(String(repeating: "a", count: 16 * 1024)))
        XCTAssertTrue(ChatMessageSize.isLarge(String(repeating: "a", count: 16 * 1024 + 1)))
        XCTAssertTrue(ChatMessageSize.isLarge(String(repeating: "🦊", count: 5000)))
        XCTAssertFalse(ChatMessageSize.isLarge(String(repeating: "x\n", count: 300)))
        XCTAssertTrue(ChatMessageSize.isLarge(String(repeating: "x\n", count: 301)))
        XCTAssertEqual(ChatMessageSize.countLines(in: "a\r\nb\rc\nd"), 4)
    }

    func testTitleIsPlainBoundedHeadingOrFallback() {
        XCTAssertEqual(ChatLargeMessage(role: .engine, text: "# **Session** `brief`\n" + long)?.title, "Session brief")
        XCTAssertEqual(ChatLargeMessage(role: .peer, text: long)?.title, "Full message")
        XCTAssertEqual(ChatLargeMessage(role: .engine, text: "```\n# Not a heading\n```\n" + long)?.title, "Full message")
        XCTAssertLessThanOrEqual(ChatLargeMessage(role: .engine, text: "# " + long)?.title.count ?? 0, 120)
    }

    func testLiveHistoryAndReconnectMakeTheSamePresentationAndKeepAllText() throws {
        let item = ChatItems.message("brief", seq: 1, role: .engine, "# Session brief\n" + long)
        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = [item]
        var frame = Boss_Client_V1_ConversationFrame()
        frame.cursor.epochID = "generation"
        frame.cursor.seq = 1
        frame.body = .snapshot(snapshot)
        var projection = ConversationProjection()
        _ = projection.apply(frame)
        let live = try message(in: ChatTimeline.liveRows(projection))
        var pages = ChatHistory()
        pages.merge(ChatItems.page(session: "earlier", startedAtMs: 1, [item]))
        let history = try message(in: pages.rows(excluding: []).filter { $0.content != .sessionStarted })
        projection.prepareForSubscription()
        _ = projection.apply(frame)
        let reconnected = try message(in: ChatTimeline.liveRows(projection))
        XCTAssertNotNil(live.largeMessage)
        XCTAssertEqual(live.largeMessage, history.largeMessage)
        XCTAssertEqual(live.largeMessage, reconnected.largeMessage)
        XCTAssertEqual(live.text, item.message.text)
        XCTAssertEqual(history.text, item.message.text)
        XCTAssertEqual(reconnected.text, item.message.text)
    }

    private func message(in rows: [ChatRow]) throws -> ChatMessageRow {
        guard case .message(let message) = try XCTUnwrap(rows.first).content else {
            throw NSError(domain: "Expected message", code: 1)
        }
        return message
    }
}
