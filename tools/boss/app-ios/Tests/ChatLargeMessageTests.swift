import BossChatPresentation
import BossClientKit
import BossClientProtocol
import XCTest

@testable import BossIOS

final class ChatLargeMessageTests: XCTestCase {
    private let long = String(repeating: "context ", count: 2200)

    func testOnlyAutomaticSendersCollapse() {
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

    func testEightKilobyteHandoffCollapsesLiveAndFromHistory() throws {
        let handoff = eightKilobyteHandoff()
        XCTAssertGreaterThan(handoff.utf8.count, 7 * 1024)
        XCTAssertLessThan(handoff.utf8.count, ChatMessageSize.conversationalByteThreshold)

        for role in [Boss_Client_V1_MessageRole.engine, .peer, .unspecified, .UNRECOGNIZED(99)] {
            XCTAssertEqual(ChatLargeMessage(role: role, text: handoff)?.title, "Handoff updated")
        }
        XCTAssertNil(ChatLargeMessage(role: .user, text: handoff))
        XCTAssertNil(ChatLargeMessage(role: .coordinator, text: handoff))

        let item = ChatItems.message("handoff", seq: 1, role: .engine, handoff)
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
        XCTAssertEqual(live.largeMessage?.title, "Handoff updated")
        XCTAssertEqual(history.largeMessage?.title, "Handoff updated")
        XCTAssertEqual(reconnected.largeMessage?.title, "Handoff updated")
        XCTAssertEqual(live.largeMessage, history.largeMessage)
        XCTAssertEqual(live.text, item.message.text)
        XCTAssertEqual(history.text, item.message.text)
    }

    func testTitleIsSharedKnownHeaderHeadingOrFallback() {
        XCTAssertEqual(
            ChatLargeMessage(role: .engine, text: "# **Session** `brief`\n" + long)?.title,
            "Session brief"
        )
        XCTAssertEqual(ChatLargeMessage(role: .peer, text: long)?.title, "Full message")
        XCTAssertEqual(
            ChatLargeMessage(role: .engine, text: "```\n# Not a heading\n```\n" + long)?.title,
            "Full message"
        )
        XCTAssertLessThanOrEqual(
            ChatLargeMessage(role: .engine, text: "# " + long)?.title.count ?? 0,
            ChatMessageSize.maxTitleLength
        )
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

    private func eightKilobyteHandoff() -> String {
        let header = """
        [Boss handoff update write_id=hw_8k from=main]
        Another coordinator instance (main) updated `coordinator.handoff`. Treat this as the current operator-stated handoff:
        --- handoff begins ---
        ## Current session handoff

        """
        var body = ""
        var index = 1
        while header.utf8.count + body.utf8.count < 8 * 1024 {
            body += "- Handoff bullet \(index): active branch status and verification notes for the current session.\n"
            index += 1
        }
        return header + body + "--- handoff ends ---\n"
    }

    private func message(in rows: [ChatRow]) throws -> ChatMessageRow {
        guard case .message(let message) = try XCTUnwrap(rows.first).content else {
            throw NSError(domain: "Expected message", code: 1)
        }
        return message
    }
}
