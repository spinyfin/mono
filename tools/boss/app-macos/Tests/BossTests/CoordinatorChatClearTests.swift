import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatClearTests: XCTestCase {
    /// The engine side of the model's requests.
    private final class Wire {
        var fetches: [(id: String, afterSeq: UInt64)] = []
        var historyIds: [String] = []
        var setCleared: [Bool] = []

        @MainActor
        func connect(_ model: CoordinatorChatModel) {
            model.fetch = { afterSeq in
                let id = "fetch-\(self.fetches.count)"
                self.fetches.append((id, afterSeq))
                return id
            }
            model.fetchHistory = { _, _, _ in
                let id = "history-\(self.historyIds.count)"
                self.historyIds.append(id)
                return id
            }
            model.setCleared = { cleared in
                self.setCleared.append(cleared)
                return "clear-\(self.setCleared.count)"
            }
            model.appSessionRegistered()
        }
    }

    private let shown = CoordinatorChatClearState(cleared: false, revision: 0)
    private let cleared = CoordinatorChatClearState(cleared: true, revision: 1)

    private func message(_ id: String, seq: UInt64) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: seq,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator, text: id, clientMessageId: nil, messageId: nil, sender: nil
            ))
        )
    }

    private func pendingPermission(seq: UInt64) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: "ask", seq: seq, updatedSeq: seq, tsMs: seq,
            kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "request-1",
                options: [CoordinatorChatPermissionOption(optionId: "allow", optionKind: .allowOnce, name: "Allow")],
                resolution: .pending,
                title: "Run a command?",
                toolKind: .execute,
                input: nil,
                toolCallId: nil
            ))
        )
    }

    private func snapshot(
        _ items: [CoordinatorChatItem],
        clear: CoordinatorChatClearState?
    ) -> CoordinatorChatOutcome {
        .fetch(CoordinatorChatFetchOutcome(
            generation: "live",
            items: items,
            lastSeq: 10,
            state: .initial,
            inProgress: nil,
            clear: clear
        ))
    }

    private func earlierPage() -> CoordinatorChatOutcome {
        let item = message("yesterday", seq: 1)
        return .history(CoordinatorChatHistoryPage(
            items: [CoordinatorChatHistoricalItem(
                itemUid: "gen:old:yesterday", sessionId: "gen:old", turnUid: "gen:old:turn:1",
                createdAtMs: 1, item: item, itemSeq: 1
            )],
            sessionDividers: [],
            nextCursor: nil
        ))
    }

    private func shownIds(_ model: CoordinatorChatModel) -> [String] {
        model.timelineEntries.compactMap {
            guard case let .item(entry) = $0 else { return nil }
            return entry.item.id
        }
    }

    /// A connected model showing one earlier session and a live one.
    private func loadedModel(_ wire: Wire) throws -> CoordinatorChatModel {
        let model = CoordinatorChatModel()
        wire.connect(model)
        model.apply(snapshot([message("old", seq: 2), pendingPermission(seq: 3)], clear: shown), requestId: "fetch-0")
        model.apply(earlierPage(), requestId: try XCTUnwrap(wire.historyIds.last))
        XCTAssertEqual(shownIds(model), ["yesterday", "old", "ask"])
        return model
    }

    func testClearingDropsOldMessagesAndKeepsTheQuestionAndDraft() throws {
        let wire = Wire()
        let model = try loadedModel(wire)
        model.draft = "half a thought"

        model.clearChat()
        XCTAssertEqual(wire.setCleared, [true])
        model.apply(.clearState(cleared), requestId: "clear-1")

        XCTAssertEqual(wire.fetches.last?.afterSeq, 0)
        XCTAssertEqual(wire.historyIds.count, 2)
        model.apply(snapshot([pendingPermission(seq: 3)], clear: cleared), requestId: wire.fetches.last?.id)

        XCTAssertEqual(shownIds(model), ["ask"])
        XCTAssertEqual(model.draft, "half a thought")
        XCTAssertTrue(model.canShowEarlierMessages)
    }

    func testAClearFromAnotherDeviceAndItsUndoReloadTheChat() throws {
        let wire = Wire()
        let model = try loadedModel(wire)

        model.apply(CoordinatorChatTopicEvent(generation: "", update: .clearState(cleared)))
        model.apply(snapshot([], clear: cleared), requestId: wire.fetches.last?.id)
        XCTAssertEqual(shownIds(model), [])

        model.showEarlierMessages()
        XCTAssertEqual(wire.setCleared, [false])
        let restored = CoordinatorChatClearState(cleared: false, revision: 2)
        model.apply(CoordinatorChatTopicEvent(generation: "", update: .clearState(restored)))
        XCTAssertEqual(wire.fetches.last?.afterSeq, 0)
        model.apply(snapshot([message("old", seq: 2)], clear: restored), requestId: wire.fetches.last?.id)
        model.apply(earlierPage(), requestId: wire.historyIds.last)

        XCTAssertEqual(shownIds(model), ["yesterday", "old"])
        XCTAssertFalse(model.canShowEarlierMessages)
    }

    func testAClearMissedWhileDisconnectedAppliesOnReconnect() throws {
        let wire = Wire()
        let model = try loadedModel(wire)

        model.connectionLost()
        model.appSessionRegistered()
        XCTAssertEqual(wire.fetches.last?.afterSeq, 10)
        model.apply(snapshot([], clear: cleared), requestId: wire.fetches.last?.id)

        XCTAssertEqual(wire.fetches.last?.afterSeq, 0)
        model.apply(snapshot([message("new", seq: 11)], clear: cleared), requestId: wire.fetches.last?.id)
        XCTAssertEqual(shownIds(model), ["new"])
    }

    func testAPageAskedForBeforeTheClearIsIgnored() throws {
        let wire = Wire()
        let model = CoordinatorChatModel()
        wire.connect(model)
        model.apply(snapshot([], clear: shown), requestId: "fetch-0")
        let stale = try XCTUnwrap(wire.historyIds.last)

        model.apply(.clearState(cleared), requestId: nil)
        model.apply(earlierPage(), requestId: stale)

        XCTAssertEqual(shownIds(model), [])
    }

    func testAnEngineWithoutClearingHidesTheAction() {
        let wire = Wire()
        let model = CoordinatorChatModel()
        wire.connect(model)
        model.apply(snapshot([message("old", seq: 2)], clear: nil), requestId: "fetch-0")

        XCTAssertFalse(model.canClearChat)
        model.clearChat()
        XCTAssertEqual(wire.setCleared, [])
    }

    func testDecodesTheClearPointFromFetchReplyAndPush() throws {
        let client = EngineClient(socketPath: "/tmp/unused-coordinator-chat-clear.sock")
        let point: [String: Any] = ["cleared": true, "revision": 4]
        let expected = CoordinatorChatClearState(cleared: true, revision: 4)

        XCTAssertEqual(
            client.parseCoordinatorChatTopicUpdate(["type": "clear_state", "clear": point]),
            .clearState(expected)
        )
        XCTAssertEqual(
            client.parseCoordinatorChatOutcome(["type": "clear_state", "cleared": true, "revision": 4]),
            .clearState(expected)
        )
    }
}
