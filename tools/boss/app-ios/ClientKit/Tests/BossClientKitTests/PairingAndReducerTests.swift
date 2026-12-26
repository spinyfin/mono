import BossClientProtocol
import XCTest

@testable import BossClientKit

private let invite = String(repeating: "A", count: 43)  // 32 zero bytes

final class PairingURITests: XCTestCase {
    func testParsesAFormEncodedLink() throws {
        let link = "  boss-pair://v1?endpoint=engine.example.ts.net%3A9443&ca=AQID_-8&invite=\(invite)"
            + "&name=Studio+Mac%20%28home%29&future=ignored\n"
        let parsed = try PairingURI(parsing: link)

        XCTAssertEqual(parsed.endpoint.host, "engine.example.ts.net")
        XCTAssertEqual(parsed.endpoint.port, 9443)
        XCTAssertEqual(parsed.endpoint.addressFamily, .name)
        XCTAssertEqual(parsed.caCertificateDER, Data([1, 2, 3, 0xFF, 0xEF]))
        XCTAssertEqual(parsed.invite, invite)
        XCTAssertEqual(parsed.engineName, "Studio Mac (home)")
        XCTAssertFalse(String(describing: parsed).contains(invite))
        XCTAssertFalse(String(reflecting: parsed).contains(invite))
    }

    func testALinkWithoutACertificateUsesSystemTrust() throws {
        let parsed = try PairingURI(parsing: "boss-pair://v1?endpoint=100.64.0.7:9443&invite=\(invite)&name=m")

        XCTAssertNil(parsed.caCertificateDER)
        XCTAssertEqual(parsed.endpoint.addressFamily, .ipv4)
    }

    func testRejectsBadLinks() {
        let valid = "endpoint=h:1&ca=AQID&invite=\(invite)&name=n"
        let cases: [(String, PairingURIError)] = [
            ("https://v1?\(valid)", .notAPairingLink),
            ("boss-pair://v2?\(valid)", .unsupportedVersion),
            ("boss-pair://v1?\(valid)&name=other", .duplicateParameter),
            ("boss-pair://v1?\(valid)&x=%FF", .malformed),
            ("boss-pair://v1?endpoint=h:1&invite=\(invite)", .missingParameter("name")),
            ("boss-pair://v1?endpoint=h:1&name=n", .missingParameter("invite")),
            ("boss-pair://v1?invite=\(invite)&name=n", .missingParameter("endpoint")),
            ("boss-pair://v1?endpoint=h&invite=\(invite)&name=n", .invalidEndpoint),
            ("boss-pair://v1?endpoint=h:1&ca=&invite=\(invite)&name=n", .invalidCertificate),
            ("boss-pair://v1?endpoint=h:1&ca=AQI%3D&invite=\(invite)&name=n", .invalidCertificate),
            ("boss-pair://v1?endpoint=h:1&invite=AQID&name=n", .invalidInvite),
        ]
        for (link, expected) in cases {
            XCTAssertThrowsError(try PairingURI(parsing: link), link) { error in
                XCTAssertEqual(error as? PairingURIError, expected, link)
            }
        }
    }

    func testEndpointForms() {
        let ipv6 = EngineEndpoint("[fd7a:115c:a1e0::1]:9443")
        XCTAssertEqual(ipv6?.host, "fd7a:115c:a1e0::1")
        XCTAssertEqual(ipv6?.addressFamily, .ipv6)
        XCTAssertEqual(ipv6?.description, "[fd7a:115c:a1e0::1]:9443")

        for invalid in ["::1:9443", "[host]:1", "[::1]", ":1", "h:", "h:0", "h:65536", "h:+1", "a b:1", "u@h:1"] {
            XCTAssertNil(EngineEndpoint(invalid), invalid)
        }
    }
}

private func cursor(_ seq: UInt64, epoch: String = "e1") -> Boss_Client_V1_Cursor {
    var cursor = Boss_Client_V1_Cursor()
    cursor.epochID = epoch
    cursor.seq = seq
    return cursor
}

/// Builders for `WatchConversation` frames, shared with the stream tests.
enum Frames {
    static func frame(
        _ seq: UInt64, epoch: String = "e1", _ body: Boss_Client_V1_ConversationFrame.OneOf_Body?
    ) -> Boss_Client_V1_ConversationFrame {
        var frame = Boss_Client_V1_ConversationFrame()
        frame.cursor = cursor(seq, epoch: epoch)
        frame.body = body
        return frame
    }

    static func item(_ id: String, seq: UInt64, updated: UInt64? = nil, text: String = "") -> Boss_Client_V1_ChatItem {
        var message = Boss_Client_V1_ChatMessage()
        message.role = .coordinator
        message.text = text
        var item = Boss_Client_V1_ChatItem()
        item.id = id
        item.seq = seq
        item.updatedSeq = updated ?? seq
        item.body = .message(message)
        return item
    }

    static func snapshot(
        _ seq: UInt64, epoch: String = "e1", items: [Boss_Client_V1_ChatItem] = [],
        reset: Boss_Client_V1_ResetReason = .unspecified
    ) -> Boss_Client_V1_ConversationFrame {
        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = items
        snapshot.resetReason = reset
        return frame(seq, epoch: epoch, .snapshot(snapshot))
    }

    static func upsert(_ seq: UInt64, _ item: Boss_Client_V1_ChatItem) -> Boss_Client_V1_ConversationFrame {
        frame(seq, .item(item))
    }

    static func delta(_ seq: UInt64, _ id: String, offset: UInt64, _ text: String) -> Boss_Client_V1_ConversationFrame {
        var delta = Boss_Client_V1_MessageDelta()
        delta.itemID = id
        delta.offset = offset
        delta.text = text
        return frame(seq, .delta(delta))
    }

    static func caughtUp(_ seq: UInt64, epoch: String = "e1") -> Boss_Client_V1_ConversationFrame {
        frame(seq, epoch: epoch, .caughtUp(Boss_Client_V1_CaughtUp()))
    }
}

final class ConversationProjectionTests: XCTestCase {
    private func caughtUp(at seq: UInt64) -> ConversationProjection {
        var projection = ConversationProjection()
        XCTAssertEqual(projection.apply(Frames.snapshot(seq)), .applied)
        XCTAssertEqual(projection.apply(Frames.caughtUp(seq)), .caughtUp)
        return projection
    }

    func testAnIdleCoordinatorGoesLiveWithoutMovingTheCursor() {
        var idle = Boss_Client_V1_ConversationState()
        idle.phase = .idle
        var state = Frames.frame(0, .state(idle))
        state.clearCursor()
        var done = Frames.caughtUp(0)
        done.clearCursor()

        var fresh = ConversationProjection()
        XCTAssertEqual(fresh.apply(state), .applied)
        XCTAssertEqual(fresh.apply(done), .caughtUp)
        XCTAssertNil(fresh.resumeCursor)
        XCTAssertEqual(fresh.items, [])

        var projection = ConversationProjection()
        _ = projection.apply(Frames.snapshot(5, items: [Frames.item("a", seq: 4)]))
        _ = projection.apply(Frames.delta(6, "m", offset: 0, "partial"))
        projection.prepareForSubscription()
        XCTAssertEqual(projection.apply(state), .applied)
        XCTAssertEqual(projection.apply(done), .caughtUp)
        XCTAssertEqual(projection.state, idle)
        XCTAssertEqual(projection.items.map(\.id), ["a"])
        XCTAssertNil(projection.inProgress)
        XCTAssertEqual(projection.resumeCursor, cursor(6))
    }

    func testAColdStartAsksForASnapshot() {
        XCTAssertNil(ConversationProjection().resumeCursor)
    }

    func testItemsUpsertByIdAndStayInSeqOrder() {
        var projection = caughtUp(at: 5)
        _ = projection.apply(Frames.upsert(8, Frames.item("b", seq: 8, text: "second")))
        _ = projection.apply(Frames.upsert(9, Frames.item("a", seq: 6, updated: 9, text: "first")))
        _ = projection.apply(Frames.upsert(10, Frames.item("b", seq: 8, updated: 10, text: "edited")))
        _ = projection.apply(Frames.upsert(10, Frames.item("b", seq: 8, updated: 8, text: "stale")))

        XCTAssertEqual(projection.items.map(\.id), ["a", "b"])
        XCTAssertEqual(projection.items.last?.message.text, "edited")
        XCTAssertEqual(projection.resumeCursor?.seq, 10)
    }

    func testDeltasExtendTheMessageByUTF8OffsetUntilItsItemArrives() {
        var projection = caughtUp(at: 5)
        _ = projection.apply(Frames.delta(6, "m", offset: 0, "héllo "))
        _ = projection.apply(Frames.delta(7, "m", offset: 7, "world"))
        XCTAssertEqual(projection.inProgress?.text, "héllo world")

        _ = projection.apply(Frames.upsert(8, Frames.item("m", seq: 6, updated: 8, text: "héllo world")))
        XCTAssertNil(projection.inProgress)
        // Late text for the finished message changes nothing.
        XCTAssertEqual(projection.apply(Frames.delta(9, "m", offset: 40, "x")), .applied)
        XCTAssertNil(projection.inProgress)
    }

    func testAGapReopensFromTheLastDurableCursorAndHeals() {
        var projection = caughtUp(at: 5)
        _ = projection.apply(Frames.delta(6, "m", offset: 0, "ab"))

        XCTAssertEqual(projection.apply(Frames.delta(9, "m", offset: 4, "ef")), .reopen)
        XCTAssertEqual(projection.resumeCursor?.seq, 5)

        projection.prepareForSubscription()
        XCTAssertEqual(projection.apply(Frames.delta(9, "m", offset: 0, "abcdef")), .applied)
        XCTAssertEqual(projection.apply(Frames.caughtUp(9)), .caughtUp)
        XCTAssertEqual(projection.inProgress?.text, "abcdef")
        XCTAssertEqual(projection.resumeCursor?.seq, 9)
    }

    func testAResumeMovesTheCursorOnlyOnceCaughtUp() {
        var projection = caughtUp(at: 5)
        projection.prepareForSubscription()
        _ = projection.apply(Frames.upsert(8, Frames.item("b", seq: 8)))
        // An interrupted replay must be asked for again from the same place.
        XCTAssertEqual(projection.resumeCursor?.seq, 5)

        _ = projection.apply(Frames.upsert(9, Frames.item("a", seq: 6, updated: 9)))
        XCTAssertEqual(projection.apply(Frames.caughtUp(9)), .caughtUp)
        XCTAssertEqual(projection.resumeCursor?.seq, 9)
        XCTAssertEqual(projection.items.map(\.id), ["a", "b"])
    }

    func testANewEpochReplacesEverythingAtOnce() {
        var projection = ConversationProjection()
        _ = projection.apply(Frames.snapshot(5, items: [Frames.item("old", seq: 4)]))
        XCTAssertEqual(projection.apply(Frames.caughtUp(1, epoch: "e2")), .reopen)

        _ = projection.apply(
            Frames.snapshot(1, epoch: "e2", items: [Frames.item("new", seq: 1)], reset: .epochChanged))

        XCTAssertEqual(projection.items.map(\.id), ["new"])
        XCTAssertEqual(projection.lastResetReason, .epochChanged)
        XCTAssertEqual(projection.resumeCursor, cursor(1, epoch: "e2"))
    }

    func testAResumeReplacesOrDiscardsStalePartialText() {
        var projection = caughtUp(at: 5)
        _ = projection.apply(Frames.delta(6, "m", offset: 0, "old"))

        projection.prepareForSubscription()
        var message = Boss_Client_V1_InProgressMessage()
        message.itemID = "m"
        message.role = .coordinator
        message.text = "new"
        XCTAssertEqual(projection.apply(Frames.frame(7, .inProgress(message))), .applied)
        XCTAssertEqual(projection.apply(Frames.caughtUp(7)), .caughtUp)
        XCTAssertEqual(projection.inProgress?.text, "new")

        // A resume that does not send the partial text again drops it.
        projection.prepareForSubscription()
        XCTAssertEqual(projection.apply(Frames.caughtUp(7)), .caughtUp)
        XCTAssertNil(projection.inProgress)
    }

    func testUnknownFramesAreIgnored() {
        var projection = caughtUp(at: 5)

        XCTAssertEqual(projection.apply(Frames.frame(7, nil)), .ignored)
        XCTAssertEqual(projection.resumeCursor?.seq, 5)
    }
}

final class NavigatorProjectionTests: XCTestCase {
    private func card(_ id: String, _ section: Boss_Client_V1_NavigatorSection, key: String)
        -> Boss_Client_V1_NavigatorCard
    {
        var card = Boss_Client_V1_NavigatorCard()
        card.rootID = id
        card.section = section
        card.sortKey = key
        return card
    }

    private func frame(
        _ seq: UInt64, epoch: String = "e1", _ body: Boss_Client_V1_NavigatorFrame.OneOf_Body
    ) -> Boss_Client_V1_NavigatorFrame {
        var frame = Boss_Client_V1_NavigatorFrame()
        frame.cursor = cursor(seq, epoch: epoch)
        frame.body = body
        return frame
    }

    private func snapshot(_ cards: [Boss_Client_V1_NavigatorCard]) -> Boss_Client_V1_NavigatorFrame.OneOf_Body {
        var snapshot = Boss_Client_V1_NavigatorSnapshot()
        snapshot.cards = cards
        return .snapshot(snapshot)
    }

    private func delta(
        base: UInt64, upserted: [Boss_Client_V1_NavigatorCard] = [], removed: [String] = []
    ) -> Boss_Client_V1_NavigatorFrame.OneOf_Body {
        var delta = Boss_Client_V1_NavigatorDelta()
        delta.baseSeq = base
        delta.upsertedCards = upserted
        delta.removedRootIds = removed
        return .delta(delta)
    }

    func testDeltasApplyOnTopOfTheirBaseRevision() {
        var projection = NavigatorProjection()
        _ = projection.apply(frame(3, snapshot([
            card("w", .working, key: "a"), card("r2", .ready, key: "b"), card("r1", .ready, key: "B"),
        ])))
        XCTAssertEqual(projection.cards.map(\.rootID), ["r1", "r2", "w"])

        let change = delta(base: 3, upserted: [card("r2", .working, key: "0")], removed: ["r1"])
        XCTAssertEqual(projection.apply(frame(4, change)), .applied)
        XCTAssertEqual(projection.cards.map(\.rootID), ["r2", "w"])
        XCTAssertEqual(projection.resumeCursor, cursor(4))
        XCTAssertEqual(projection.apply(frame(4, .caughtUp(Boss_Client_V1_CaughtUp()))), .caughtUp)
    }

    func testAMissedRevisionOrNewEpochReopens() {
        var projection = NavigatorProjection()
        _ = projection.apply(frame(3, snapshot([card("a", .ready, key: "a")])))

        XCTAssertEqual(projection.apply(frame(6, delta(base: 5, removed: ["a"]))), .reopen)
        XCTAssertEqual(projection.apply(frame(4, epoch: "e2", delta(base: 3, removed: ["a"]))), .reopen)
        XCTAssertEqual(projection.cards.map(\.rootID), ["a"])
        XCTAssertEqual(projection.resumeCursor, cursor(3))
    }
}
