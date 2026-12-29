import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatHistoryScrollbackTests: XCTestCase {
    func testMessageSizeCacheTracksRevisionsSessionsAndSameSequenceReplacement() {
        let cache = CoordinatorChatMessageSizeCache()
        func entry(_ session: String, _ seq: UInt64, _ text: String) -> CoordinatorChatTimelineEntry {
            .item(CoordinatorChatTimelineItem(
                id: "\(session):reply", sessionId: session, generationId: session,
                item: makeMessage(id: "reply", seq: seq, tsMs: 1, role: .coordinator, text: text), isLive: true
            ))
        }
        func mounted(_ entries: [CoordinatorChatTimelineEntry]) -> [String] {
            cache.segments(of: entries).compactMap {
                if case let .mounted(entry) = $0 { return entry.id }
                return nil
            }
        }
        let tall = String(repeating: "line\n", count: 42)
        XCTAssertEqual(mounted([entry("one", 1, "short")]), [])
        XCTAssertEqual(mounted([entry("one", 2, tall)]), ["one:reply"])
        XCTAssertEqual(mounted([entry("one", 2, "short")]), [])
        XCTAssertEqual(mounted([entry("one", 3, tall), entry("two", 3, "short")]), ["one:reply"])
        XCTAssertEqual(mounted([]), [])
        XCTAssertEqual(mounted([entry("one", 3, "short")]), [])
    }

    func testTimelineSegmentsInvalidateAfterItemAndGenerationChanges() {
        let model = CoordinatorChatModel()
        let short = makeMessage(id: "reply", seq: 1, tsMs: 1, role: .coordinator, text: "short")
        model.loadFixture(generation: "one", items: [short])
        guard case .lazy? = model.timelineSegments.last else { return XCTFail("Short reply must remain lazy") }
        let tall = makeMessage(id: "reply", seq: 2, tsMs: 1, role: .coordinator, text: String(repeating: "line\n", count: 42))
        model.apply(CoordinatorChatTopicEvent(generation: "one", update: .item(tall)))
        guard case .mounted? = model.timelineSegments.last else { return XCTFail("Updated tall reply must stay mounted") }
        model.loadFixture(generation: "two", items: [short])
        guard case .lazy? = model.timelineSegments.last else { return XCTFail("New generation must not reuse old segments") }
    }

    func testCollapsedAutomaticMessagesStayLazyAndTogglingPreservesSegments() {
        let model = CoordinatorChatModel()
        let prose = wrappingCompactAutomaticProse()
        let sample = CoordinatorChatMessageItem(
            role: .engine, text: prose, clientMessageId: nil, messageId: nil, sender: nil
        )
        XCTAssertTrue(CoordinatorChatLargeMessagePresentation(text: prose, role: .engine).isCompactAutomatic)
        XCTAssertFalse(CoordinatorChatTimelineSegment.isOversizedMessage(sample))
        let items = (1...240).map { index in
            makeMessage(id: "report-\(index)", seq: UInt64(index), tsMs: 1,
                role: index.isMultiple(of: 2) ? .engine : .peer, text: prose)
        }
        model.loadFixture(generation: "reports", items: items)
        assertCollapsedAutomaticReportsStayLazy(
            model: model,
            total: items.count,
            toggleIDs: ["gen:reports:report-10", "gen:reports:report-100", "gen:reports:report-240"],
            logLabel: "COLLAPSED_REPORT_ROWS"
        )
    }

    func testCollapsedAutomaticMessagesInterspersedWithShortRowsStayLazy() {
        let model = CoordinatorChatModel()
        let prose = wrappingCompactAutomaticProse()
        var items: [CoordinatorChatItem] = []
        for index in 1...120 {
            items.append(makeMessage(
                id: "short-\(index)", seq: UInt64(index * 2 - 1), tsMs: 1,
                role: .coordinator, text: "Short ack \(index)."
            ))
            items.append(makeMessage(
                id: "report-\(index)", seq: UInt64(index * 2), tsMs: 1,
                role: index.isMultiple(of: 2) ? .engine : .peer, text: prose
            ))
        }
        model.loadFixture(generation: "mixed", items: items)
        assertCollapsedAutomaticReportsStayLazy(
            model: model,
            total: items.count,
            toggleIDs: ["gen:mixed:report-10", "gen:mixed:report-60", "gen:mixed:report-120"],
            logLabel: "COLLAPSED_MIXED_REPORT_ROWS"
        )
    }

    func testTogglingLargeAutomaticMessageLeavesNeighbourSegmentsAndContainersUnchanged() {
        let model = CoordinatorChatModel()
        let largeAutomatic = "[Boss handoff update write_id=hw_mid from=main]\n"
            + (1...180).map { "Line \($0): detailed automatic handoff entry." }.joined(separator: "\n")
        for runLength in [8, 24] {
            var items: [CoordinatorChatItem] = []
            for idx in 1...runLength {
                items.append(makeMessage(id: "before-\(idx)", seq: UInt64(idx), tsMs: 1,
                    role: idx.isMultiple(of: 2) ? .coordinator : .operator, text: "Before \(idx)"))
            }
            items.append(makeMessage(id: "auto-mid", seq: UInt64(runLength + 1), tsMs: 1,
                role: .engine, text: largeAutomatic))
            for idx in 1...runLength {
                items.append(makeMessage(id: "after-\(idx)", seq: UInt64(runLength + 1 + idx), tsMs: 1,
                    role: idx.isMultiple(of: 2) ? .coordinator : .operator, text: "After \(idx)"))
            }
            model.loadFixture(generation: "run-\(runLength)", items: items)
            XCTAssertEqual(
                model.timelineSegments.map(\.id),
                [
                    "lazy-start-gen:run-\(runLength):before-1",
                    "mounted-gen:run-\(runLength):auto-mid",
                    "lazy-start-gen:run-\(runLength):after-1",
                ],
                "Oversized automatic messages stay isolated; short neighbours stay lazy (runLength=\(runLength))"
            )
            let before = model.timelineSegments.map { segment -> String in
                switch segment {
                case let .mounted(entry): return "mounted:\(entry.id)"
                case let .lazy(entries, anchorAtEnd, _): return "lazy:\(segment.id):\(anchorAtEnd):\(entries.map(\.id).joined(separator: ","))"
                }
            }
            let entryID = "gen:run-\(runLength):auto-mid"
            model.setMessageExpanded(entryID, true)
            let during = model.timelineSegments.map { segment -> String in
                switch segment {
                case let .mounted(entry): return "mounted:\(entry.id)"
                case let .lazy(entries, anchorAtEnd, _): return "lazy:\(segment.id):\(anchorAtEnd):\(entries.map(\.id).joined(separator: ","))"
                }
            }
            model.setMessageExpanded(entryID, false)
            let after = model.timelineSegments.map { segment -> String in
                switch segment {
                case let .mounted(entry): return "mounted:\(entry.id)"
                case let .lazy(entries, anchorAtEnd, _): return "lazy:\(segment.id):\(anchorAtEnd):\(entries.map(\.id).joined(separator: ","))"
                }
            }
            XCTAssertEqual(during, before, "Expanding must not change neighbouring segment ids or containers (runLength=\(runLength))")
            XCTAssertEqual(after, before, "Collapsing must not change neighbouring segment ids or containers (runLength=\(runLength))")
        }
    }

    // MARK: - Helpers

    private func makeState(
        phase: CoordinatorChatConnectionPhase = .idle,
        lastSeq: UInt64 = 0,
        agentName: String? = "claude-agent-acp",
        model: String? = "claude-opus-4-6"
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: false,
            lastSeq: lastSeq,
            phase: phase,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: agentName,
            agentVersion: "0.110.0",
            mode: "auto",
            model: model,
            sessionId: "sess-1",
            usage: nil
        )
    }

    private func makeMessage(
        id: String,
        seq: UInt64,
        tsMs: UInt64,
        role: CoordinatorChatMessageRole,
        text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: tsMs,
            kind: .message(CoordinatorChatMessageItem(
                role: role,
                text: text,
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
    }

    private func makeHistorical(
        sessionId: String,
        turnSeq: Int = 1,
        item: CoordinatorChatItem,
        compactionBefore: Bool = false,
        productIds: [String] = [],
        primaryProductId: String? = nil
    ) -> CoordinatorChatHistoricalItem {
        CoordinatorChatHistoricalItem(
            itemUid: "\(sessionId):\(item.id)",
            sessionId: sessionId,
            turnUid: "\(sessionId):turn:\(turnSeq)",
            compactionBefore: compactionBefore,
            createdAtMs: item.tsMs,
            item: item,
            itemSeq: item.seq,
            productIds: productIds,
            primaryProductId: primaryProductId
        )
    }

    private func makeDivider(
        sessionId: String,
        driver: String = "claude",
        sourceKind: String = "chat_generation",
        startedAtMs: UInt64,
        generationId: String? = nil,
        handoffWriteId: String? = nil,
        startReason: String? = nil
    ) -> CoordinatorChatSessionDivider {
        CoordinatorChatSessionDivider(
            sessionId: sessionId,
            driver: driver,
            sourceKind: sourceKind,
            startedAtMs: startedAtMs,
            endedAtMs: nil,
            generationId: generationId,
            handoffWriteId: handoffWriteId,
            spawnToken: nil,
            startReason: startReason
        )
    }

    private func wrappingCompactAutomaticProse() -> String {
        let prose = String(repeating: "Ordinary report text with wrapped prose. ", count: 90)
        XCTAssertTrue((3000..<4096).contains(prose.utf8.count))
        return prose
    }

    private func assertCollapsedAutomaticReportsStayLazy(
        model: CoordinatorChatModel,
        total: Int,
        toggleIDs: [String],
        logLabel: String
    ) {
        func mountedMessages() -> [String] {
            model.timelineSegments.compactMap {
                if case let .mounted(.item(entry)) = $0 { return entry.id }
                return nil
            }
        }
        func segmentSignatures() -> [String] {
            model.timelineSegments.map { segment in
                switch segment {
                case let .mounted(entry):
                    return "mounted:\(entry.id)"
                case let .lazy(entries, anchorAtEnd, _):
                    return "lazy:\(segment.id):\(anchorAtEnd):\(entries.count)"
                }
            }
        }
        let baselineSegments = segmentSignatures()
        XCTAssertTrue(mountedMessages().isEmpty, "Single-row reports must remain virtualized")
        for entryID in toggleIDs {
            model.setMessageExpanded(entryID, true)
            XCTAssertEqual(segmentSignatures(), baselineSegments, "Opening \(entryID) must not re-segment neighbouring rows")
            XCTAssertTrue(mountedMessages().isEmpty, "Opening \(entryID) must not force neighbour rows to mount")
            model.setMessageExpanded(entryID, false)
            XCTAssertEqual(segmentSignatures(), baselineSegments, "Closing \(entryID) must not re-segment neighbouring rows")
        }

        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 680),
            styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let realized = probe.nativeRows.frames(in: host).count
        print("\(logLabel) total=\(total) oversized=\(mountedMessages().count) realized=\(realized)")
        XCTAssertGreaterThan(realized, 0)
        XCTAssertLessThan(realized, total / 2, "A long collapsed transcript must virtualize most rows")
    }

    private func settle(_ host: NSView) {
        for _ in 0..<12 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }

    func testLiveTailFollowsLastHistoricalRowInHostedLazySegment() throws {
        for count in [1, 16, 24] {
            for anchorAtEnd in [true, false] {
                for state in ["multiple", "streaming", "failure"] {
                    let probe = CoordinatorChatRenderProbe()
                    let host = NSHostingView(rootView:
                        CoordinatorChatHistoricalTailComponentScene.fixture(
                            state: state, count: count, anchorAtEnd: anchorAtEnd
                        )
                        .environment(\.coordinatorChatRenderProbe, probe)
                    )
                    host.sizingOptions = []
                    let window = NSWindow(
                        contentRect: NSRect(x: 0, y: 0, width: 460, height: 2200),
                        styleMask: [.titled], backing: .buffered, defer: false
                    )
                    window.contentView = host
                    defer { window.contentView = nil }
                    settle(host)

                    let lastRow = try XCTUnwrap(probe.rowFrames["history-\(count)"])
                    let tailID = state == "streaming" ? "streaming-reply"
                        : state == "failure" ? "coordinator-chat-failure" : "outgoing-new"
                    let tail = try XCTUnwrap(probe.rowFrames[tailID])
                    XCTAssertGreaterThan(lastRow.height, 0)
                    XCTAssertGreaterThan(tail.height, 0)
                    XCTAssertGreaterThanOrEqual(
                        tail.minY, lastRow.maxY,
                        "\(state), \(count) historical rows, anchorAtEnd=\(anchorAtEnd)"
                    )
                }
            }
        }
    }

    // MARK: - Wire Request & Parser

    func testFetchHistoryWireRequestAndOutcomeParsing() throws {
        let client = EngineClient(socketPath: "/tmp/unused-fetch-history-wire.sock")
        let payload: [String: Any] = [
            "type": "history",
            "items": [
                [
                    "item_uid": "gen:g1:msg-1",
                    "session_id": "gen:g1",
                    "turn_uid": "gen:g1:turn:1",
                    "compaction_before": true,
                    "created_at_ms": 1_795_000_000_001 as UInt64,
                    "item_seq": 1 as UInt64,
                    "product_ids": ["prod_a", "prod_b"],
                    "primary_product_id": "prod_a",
                    "item": [
                        "id": "msg-1",
                        "seq": 1 as UInt64,
                        "updated_seq": 1 as UInt64,
                        "ts_ms": 1_795_000_000_001 as UInt64,
                        "kind": [
                            "type": "message",
                            "role": "operator",
                            "text": "Check cache status",
                        ],
                    ],
                ],
            ],
            "session_dividers": [
                [
                    "session_id": "gen:g1",
                    "driver": "claude",
                    "source_kind": "chat_generation",
                    "started_at_ms": 1_795_000_000_000 as UInt64,
                    "ended_at_ms": 1_795_000_100_000 as UInt64,
                    "generation_id": "g1",
                    "handoff_write_id": "hw-42",
                    "spawn_token": "tok-1",
                    "start_reason": "recreate_context_size_rotation",
                ],
            ],
            "next_cursor": "1795000000001:1:gen:g1:msg-1",
        ]

        let outcome = try XCTUnwrap(client.parseCoordinatorChatOutcome(payload))
        guard case let .history(page) = outcome else {
            return XCTFail("expected .history outcome, got \(outcome)")
        }
        XCTAssertEqual(page.nextCursor, "1795000000001:1:gen:g1:msg-1")
        XCTAssertEqual(page.items.count, 1)
        XCTAssertEqual(page.items[0].itemUid, "gen:g1:msg-1")
        XCTAssertTrue(page.items[0].compactionBefore)
        XCTAssertEqual(page.items[0].productIds, ["prod_a", "prod_b"])
        XCTAssertEqual(page.items[0].primaryProductId, "prod_a")
        XCTAssertEqual(page.sessionDividers.count, 1)
        XCTAssertEqual(page.sessionDividers[0].generationId, "g1")
        XCTAssertEqual(page.sessionDividers[0].handoffWriteId, "hw-42")
        XCTAssertEqual(page.sessionDividers[0].startReason, "recreate_context_size_rotation")
        XCTAssertEqual(
            page.sessionDividers[0].displayLabel,
            "New coordinator session · Claude · context rotation · handoff saved"
        )

        // Empty history page (e.g. kill-switch disabled) decodes cleanly.
        let emptyOutcome = try XCTUnwrap(client.parseCoordinatorChatOutcome(["type": "history"]))
        XCTAssertEqual(emptyOutcome, .history(.empty))
    }

    func testDurableMediaImagePathResolvesWithoutGenerationAndRejectsTraversal() {
        let storeRoot = URL(fileURLWithPath: "/tmp/state/coordinator-chat", isDirectory: true)
        let durable = CoordinatorChatImagePaths.fileURL(
            generation: nil,
            relativePath: "coordinator-chat-media/deadbeef.png",
            storeRoot: storeRoot
        )
        XCTAssertEqual(durable?.path, "/tmp/state/coordinator-chat-media/deadbeef.png")

        let isolatedRoot = URL(fileURLWithPath: "/tmp/boss-shot-1.coordinator-chat", isDirectory: true)
        let isolatedDurable = CoordinatorChatImagePaths.fileURL(
            generation: nil,
            relativePath: "coordinator-chat-media/abcd.jpg",
            storeRoot: isolatedRoot
        )
        XCTAssertEqual(isolatedDurable?.path, "/tmp/boss-shot-1.coordinator-chat-media/abcd.jpg")

        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: nil,
            relativePath: "coordinator-chat-media/../secret.png",
            storeRoot: storeRoot
        ))
        XCTAssertNil(CoordinatorChatImagePaths.fileURL(
            generation: nil,
            relativePath: "images/1-0.image",
            storeRoot: storeRoot
        ))
    }

    // MARK: - Initial Hydration, Deduplication & Product Scope

    func testInitialHydrationDeduplicatesLiveGenerationAndPreservesEarlierSession() {
        let model = CoordinatorChatModel()
        var historyRequests: [(cursor: String?, productId: String?, limit: UInt32)] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, productId, limit in
            historyRequests.append((cursor, productId, limit))
            return "hist-\(historyRequests.count)"
        }

        model.appSessionRegistered()
        XCTAssertEqual(historyRequests.count, 1)
        XCTAssertNil(historyRequests[0].cursor)
        XCTAssertNil(historyRequests[0].productId)

        let oldMsg = makeMessage(id: "msg-1", seq: 1, tsMs: 1_000, role: .operator, text: "Earlier question")
        let liveMsg = makeMessage(id: "msg-1", seq: 1, tsMs: 2_000, role: .operator, text: "Current question")

        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [liveMsg],
                lastSeq: 1,
                state: makeState(lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [
                    makeHistorical(sessionId: "gen:gen-1", item: oldMsg),
                    // Live generation copy already archived in WorkDb must not duplicate live item.
                    makeHistorical(sessionId: "gen:gen-2", item: liveMsg),
                ],
                sessionDividers: [
                    makeDivider(sessionId: "gen:gen-1", startedAtMs: 900, generationId: "gen-1"),
                    makeDivider(
                        sessionId: "gen:gen-2",
                        driver: "claude",
                        startedAtMs: 1_900,
                        generationId: "gen-2",
                        handoffWriteId: "hw-2",
                        startReason: "recreate_operator_reset"
                    ),
                ],
                nextCursor: "1000:1:gen:gen-1:msg-1"
            )),
            requestId: "hist-1"
        )

        XCTAssertEqual(model.timelineEntries.count, 3)
        XCTAssertEqual(model.timelineEntries[0].id, "gen:gen-1:msg-1")
        if case let .sessionDivider(divider) = model.timelineEntries[1] {
            XCTAssertEqual(divider.sessionId, "gen:gen-2")
            XCTAssertEqual(divider.displayLabel, "New coordinator session · Claude · manual reset · handoff saved")
        } else {
            XCTFail("expected session divider between gen-1 and gen-2")
        }
        XCTAssertEqual(model.timelineEntries[2].id, "gen:gen-2:msg-1")
        XCTAssertTrue(model.timelineEntries[2].isLive)
        XCTAssertTrue(model.hasMoreHistory)
    }

    func testSwitchingHistoryProductScopeRequestsScopedHistoryAndIgnoresStalePage() {
        let model = CoordinatorChatModel()
        var historyRequests: [(cursor: String?, productId: String?, limit: UInt32)] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, productId, limit in
            historyRequests.append((cursor, productId, limit))
            return "hist-\(historyRequests.count)"
        }

        model.appSessionRegistered()
        XCTAssertEqual(historyRequests.count, 1)
        XCTAssertNil(historyRequests[0].productId)

        // Switch to product-scoped history before hist-1 returns.
        model.setHistoryProductId("prod_boss")
        XCTAssertEqual(historyRequests.count, 2)
        XCTAssertEqual(historyRequests[1].productId, "prod_boss")

        // Stale full-timeline reply for hist-1 must be ignored.
        let stale = makeMessage(id: "msg-stale", seq: 1, tsMs: 500, role: .operator, text: "Wrong product")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:g0", item: stale)],
                sessionDividers: [],
                nextCursor: "500:1:gen:g0:msg-stale"
            )),
            requestId: "hist-1"
        )
        XCTAssertTrue(model.historyItems.isEmpty)

        // Scoped reply populates history cleanly.
        let scoped = makeMessage(id: "msg-prod", seq: 1, tsMs: 1_500, role: .operator, text: "Boss product turn")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(
                    sessionId: "gen:g1",
                    item: scoped,
                    productIds: ["prod_boss"],
                    primaryProductId: "prod_boss"
                )],
                sessionDividers: [makeDivider(sessionId: "gen:g1", startedAtMs: 1_400, generationId: "g1")],
                nextCursor: nil
            )),
            requestId: "hist-2"
        )
        XCTAssertEqual(model.historyItems.map(\.itemUid), ["gen:g1:msg-prod"])
        XCTAssertFalse(model.hasMoreHistory)
    }

    // MARK: - Generation Rollover Preservation

    func testGenerationRolloverPreservesPriorSessionsAcrossRotationDriverSwitchAndReset() {
        let model = CoordinatorChatModel()
        var historyRequests: [(cursor: String?, productId: String?, limit: UInt32)] = []
        var fetchCount = 0
        model.fetch = { _ in
            fetchCount += 1
            return "fetch-\(fetchCount)"
        }
        model.fetchHistory = { cursor, productId, limit in
            historyRequests.append((cursor, productId, limit))
            return "hist-\(historyRequests.count)"
        }

        model.appSessionRegistered()
        // Initial fetch populates gen-1.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [
                    makeMessage(id: "msg-1", seq: 1, tsMs: 1_000, role: .operator, text: "Session 1 prompt"),
                    makeMessage(id: "msg-2", seq: 2, tsMs: 1_100, role: .coordinator, text: "Session 1 reply"),
                ],
                lastSeq: 2,
                state: makeState(lastSeq: 2, agentName: "claude-agent-acp", model: "claude-opus-4-6"),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(.history(.empty), requestId: "hist-1")

        // Roll over to gen-2 (Codex switch) via topic event.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .state(makeState(phase: .starting, lastSeq: 0, agentName: "codex-acp", model: "gpt-5.4"))
        ))
        // Live items reset for gen-2, but gen-1 remains in timelineEntries above the divider.
        XCTAssertTrue(model.items.isEmpty)
        XCTAssertEqual(model.timelineEntries.map(\.id), [
            "gen:gen-1:msg-1",
            "gen:gen-1:msg-2",
            "session-divider:gen:gen-2",
        ])

        // Gen-2 fetch arrives with a leading session_started notice (suppressed below rich divider) + message.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [
                    CoordinatorChatItem(
                        id: "notice-1",
                        seq: 1,
                        updatedSeq: 1,
                        tsMs: 2_000,
                        kind: .notice(CoordinatorChatNoticeItem(
                            noticeKind: .sessionStarted,
                            text: "Coordinator session started",
                            postTokens: nil,
                            preTokens: nil,
                            trigger: nil
                        ))
                    ),
                    makeMessage(id: "msg-1", seq: 2, tsMs: 2_100, role: .coordinator, text: "Codex ready"),
                ],
                lastSeq: 2,
                state: makeState(lastSeq: 2, agentName: "codex-acp", model: "gpt-5.4"),
                inProgress: nil
            )),
            requestId: "fetch-2"
        )

        // Authoritative divider metadata arrives from refreshLatest FetchHistory.
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [],
                sessionDividers: [
                    makeDivider(
                        sessionId: "gen:gen-2",
                        driver: "codex",
                        startedAtMs: 2_000,
                        generationId: "gen-2",
                        handoffWriteId: "hw-codex",
                        startReason: "recreate_model_mismatch"
                    ),
                ],
                nextCursor: nil
            )),
            requestId: "hist-2"
        )

        XCTAssertEqual(model.timelineEntries.map(\.id), [
            "gen:gen-1:msg-1",
            "gen:gen-1:msg-2",
            "session-divider:gen:gen-2",
            "gen:gen-2:msg-1",
        ])
        if case let .sessionDivider(divider) = model.timelineEntries[2] {
            XCTAssertEqual(divider.displayLabel, "New coordinator session · Codex · model switch · handoff saved")
        } else {
            XCTFail("expected session divider for gen-2")
        }

        // Roll over to gen-3 (manual reset without handoff) via Fetch snapshot directly.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-3",
                items: [makeMessage(id: "msg-1", seq: 1, tsMs: 3_000, role: .coordinator, text: "Fresh start")],
                lastSeq: 1,
                state: makeState(lastSeq: 1, agentName: "claude-agent-acp", model: "claude-opus-4-6"),
                inProgress: nil
            )),
            requestId: nil
        )
        XCTAssertEqual(model.timelineEntries.map(\.id), [
            "gen:gen-1:msg-1",
            "gen:gen-1:msg-2",
            "session-divider:gen:gen-2",
            "gen:gen-2:msg-1",
            "session-divider:gen:gen-3",
            "gen:gen-3:msg-1",
        ])
    }

    // MARK: - Compaction Dividers & Deduplication

    func testCompactionBeforeEmitsDividerOnlyWhenNotPrecededByCompactionNotice() {
        let model = CoordinatorChatModel()
        let t1 = makeMessage(id: "m1", seq: 1, tsMs: 1_000, role: .operator, text: "Turn 1")
        let t2 = makeMessage(id: "m2", seq: 2, tsMs: 2_000, role: .operator, text: "Turn 2 after imported compaction")
        let compactionNotice = CoordinatorChatItem(
            id: "n3",
            seq: 3,
            updatedSeq: 3,
            tsMs: 2_500,
            kind: .notice(CoordinatorChatNoticeItem(
                noticeKind: .compaction,
                text: "Context compacted (manual: 40000 → 8000 tokens)",
                postTokens: 8_000,
                preTokens: 40_000,
                trigger: "manual"
            ))
        )
        let t3 = makeMessage(id: "m4", seq: 4, tsMs: 3_000, role: .operator, text: "Turn 3 after live compaction notice")

        model.loadCrossSessionFixture(
            historyItems: [
                makeHistorical(sessionId: "chs_1", turnSeq: 1, item: t1, compactionBefore: false),
                makeHistorical(sessionId: "chs_1", turnSeq: 2, item: t2, compactionBefore: true),
                makeHistorical(sessionId: "chs_1", turnSeq: 2, item: compactionNotice, compactionBefore: false),
                makeHistorical(sessionId: "chs_1", turnSeq: 3, item: t3, compactionBefore: true),
            ],
            sessionDividers: [
                makeDivider(sessionId: "chs_1", driver: "claude", sourceKind: "claude_transcript", startedAtMs: 900),
            ],
            liveGeneration: "gen-live",
            liveItems: []
        )

        // Synthetic compaction divider appears before m2, NOT duplicated before m4 (already preceded by n3).
        XCTAssertEqual(model.timelineEntries.map(\.id), [
            "chs_1:m1",
            "compaction-divider:chs_1:m2",
            "chs_1:m2",
            "chs_1:n3",
            "chs_1:m4",
            "session-divider:gen:gen-live",
        ])
    }

    // MARK: - Pagination, Prepend Version & Error Recovery

    func testPaginationPrependsOlderPageWithoutBumpingScrollVersionAndHandlesErrors() {
        let model = CoordinatorChatModel()
        var requests: [String?] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, _ in
            requests.append(cursor)
            return "hist-\(requests.count)"
        }
        model.appSessionRegistered()

        let newer = makeMessage(id: "msg-2", seq: 2, tsMs: 2_000, role: .coordinator, text: "Newer")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [newer],
                lastSeq: 2,
                state: makeState(lastSeq: 2),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        let mid = makeMessage(id: "msg-mid", seq: 2, tsMs: 1_500, role: .operator, text: "Middle")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-1", item: mid)],
                sessionDividers: [makeDivider(sessionId: "gen:gen-1", startedAtMs: 1_000, generationId: "gen-1")],
                nextCursor: "1500:2:gen:gen-1:msg-mid"
            )),
            requestId: "hist-1"
        )

        let scrollVersionBeforePage = model.scrollVersion
        let prependVersionBeforePage = model.historyPrependVersion

        XCTAssertTrue(model.loadOlderHistoryIfNeeded())
        XCTAssertTrue(model.isLoadingOlderHistory)
        // Duplicate call while in flight is ignored.
        XCTAssertFalse(model.loadOlderHistoryIfNeeded())
        XCTAssertEqual(requests, [nil, "1500:2:gen:gen-1:msg-mid"])

        // Simulate transient error: surfaces inline without breaking live chat.
        XCTAssertTrue(model.handleRequestError("coordinator_chat: temporary busy", requestId: "hist-2"))
        XCTAssertFalse(model.isLoadingOlderHistory)
        XCTAssertEqual(model.historyLoadError, "temporary busy")
        XCTAssertNil(model.failureReason)

        // Retry succeeds and prepends older item without bumping scrollVersion.
        XCTAssertTrue(model.retryOlderHistoryLoad())
        XCTAssertNil(model.historyLoadError)
        let older = makeMessage(id: "msg-old", seq: 1, tsMs: 1_000, role: .operator, text: "Oldest")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-1", item: older)],
                sessionDividers: [],
                nextCursor: nil
            )),
            requestId: "hist-3"
        )

        XCTAssertEqual(model.scrollVersion, scrollVersionBeforePage, "prepending older history must not bump tail scrollVersion")
        XCTAssertEqual(model.historyPrependVersion, prependVersionBeforePage + 1)
        XCTAssertFalse(model.hasMoreHistory)
        XCTAssertEqual(model.timelineEntries.map(\.id), [
            "gen:gen-1:msg-old",
            "gen:gen-1:msg-mid",
            "session-divider:gen:gen-2",
            "gen:gen-2:msg-2",
        ])
    }

    // MARK: - Wire payloads, divider refresh, paging and merge recovery

    func testFetchHistoryOutboundWirePayloads() {
        let client = EngineClient(socketPath: "/tmp/unused-fetch-history-outbound.sock")
        client.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        XCTAssertNotNil(client.sendCoordinatorChatFetchHistory())
        XCTAssertNotNil(client.sendCoordinatorChatFetchHistory(
            beforeCursor: "1500:2:gen:gen-1:msg-mid",
            productId: "prod_a",
            limit: 25
        ))

        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[0]["type"] as? String, "coordinator_chat")
        XCTAssertEqual(sent[0]["op"] as? String, "fetch_history")
        XCTAssertEqual((sent[0]["limit"] as? NSNumber)?.uint32Value, 100)
        XCTAssertNil(sent[0]["before_cursor"])
        XCTAssertNil(sent[0]["product_id"])

        XCTAssertEqual(sent[1]["type"] as? String, "coordinator_chat")
        XCTAssertEqual(sent[1]["op"] as? String, "fetch_history")
        XCTAssertEqual((sent[1]["limit"] as? NSNumber)?.uint32Value, 25)
        XCTAssertEqual(sent[1]["before_cursor"] as? String, "1500:2:gen:gen-1:msg-mid")
        XCTAssertEqual(sent[1]["product_id"] as? String, "prod_a")
    }

    func testRolloverDividerRefreshRetriesUntilAuthoritativeDividerArrives() {
        let model = CoordinatorChatModel()
        var requests: [(cursor: String?, limit: UInt32)] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, limit in
            requests.append((cursor, limit))
            return "hist-\(requests.count)"
        }
        model.appSessionRegistered()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessage(id: "msg-1", seq: 1, tsMs: 1_000, role: .operator, text: "One")],
                lastSeq: 1,
                state: makeState(lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(.history(.empty), requestId: "hist-1")

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .state(makeState(phase: .starting, lastSeq: 0))
        ))
        XCTAssertEqual(requests.count, 2, "rollover requests a divider refresh")

        // The archiver has not persisted gen-2 yet: the response has no divider.
        model.apply(.history(.empty), requestId: "hist-2")

        let first = makeMessage(id: "msg-1", seq: 1, tsMs: 2_000, role: .coordinator, text: "Hello")
        model.apply(CoordinatorChatTopicEvent(generation: "gen-2", update: .item(first)))
        XCTAssertEqual(requests.count, 3, "an item arriving while the divider is synthetic retries the refresh")

        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [],
                sessionDividers: [makeDivider(
                    sessionId: "gen:gen-2",
                    driver: "codex",
                    startedAtMs: 2_000,
                    generationId: "gen-2",
                    startReason: "recreate_model_mismatch"
                )],
                nextCursor: nil
            )),
            requestId: "hist-3"
        )
        let second = makeMessage(id: "msg-2", seq: 2, tsMs: 2_100, role: .coordinator, text: "More")
        model.apply(CoordinatorChatTopicEvent(generation: "gen-2", update: .item(second)))
        XCTAssertEqual(requests.count, 3, "the authoritative divider settles the refresh")
        guard case let .sessionDivider(divider) = model.timelineEntries.first(where: {
            if case .sessionDivider = $0 { return true } else { return false }
        })! else { return XCTFail("expected session divider") }
        XCTAssertEqual(divider.startReason, "recreate_model_mismatch")
    }

    func testOlderPageOfOnlyLiveRowsChainsToNextPage() {
        let model = CoordinatorChatModel()
        var requests: [String?] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, _ in
            requests.append(cursor)
            return "hist-\(requests.count)"
        }
        model.appSessionRegistered()
        let live = makeMessage(id: "msg-live", seq: 1, tsMs: 3_000, role: .coordinator, text: "Live")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [live],
                lastSeq: 1,
                state: makeState(lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-2", item: live)],
                sessionDividers: [],
                nextCursor: "cursor-1"
            )),
            requestId: "hist-1"
        )
        XCTAssertEqual(requests, [nil, "cursor-1"], "a page with nothing new to show chains to the next page")
        XCTAssertTrue(model.isLoadingOlderHistory)

        let prior = makeMessage(id: "msg-prior", seq: 1, tsMs: 1_000, role: .operator, text: "Earlier session")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-1", item: prior)],
                sessionDividers: [makeDivider(sessionId: "gen:gen-1", startedAtMs: 900, generationId: "gen-1")],
                nextCursor: nil
            )),
            requestId: "hist-2"
        )
        XCTAssertFalse(model.isLoadingOlderHistory)
        XCTAssertEqual(requests.count, 2)
        XCTAssertTrue(model.timelineEntries.contains { $0.id == "gen:gen-1:msg-prior" })
    }

    func testFailedInitialHistoryRequestSurfacesErrorAndRetrySucceeds() {
        let model = CoordinatorChatModel()
        var requests: [String?] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, _ in
            requests.append(cursor)
            return "hist-\(requests.count)"
        }
        model.appSessionRegistered()
        XCTAssertTrue(model.handleRequestError("coordinator_chat: db busy", requestId: "hist-1"))
        XCTAssertEqual(model.historyLoadError, "db busy")

        XCTAssertTrue(model.retryOlderHistoryLoad())
        XCTAssertNil(model.historyLoadError)
        XCTAssertEqual(requests.count, 2)
        XCTAssertNil(requests[1], "retry resends the initial request")

        let old = makeMessage(id: "msg-old", seq: 1, tsMs: 1_000, role: .operator, text: "Old")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-1", item: old)],
                sessionDividers: [],
                nextCursor: nil
            )),
            requestId: "hist-2"
        )
        XCTAssertNil(model.historyLoadError)
        XCTAssertTrue(model.hasCompletedInitialHistoryFetch)
        XCTAssertEqual(model.historyItems.map(\.itemUid), ["gen:gen-1:msg-old"])
    }

    func testRefreshAfterMissedRolloversPagesUntilItMeetsLoadedHistory() {
        let model = CoordinatorChatModel()
        var requests: [(cursor: String?, limit: UInt32)] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, limit in
            requests.append((cursor, limit))
            return "hist-\(requests.count)"
        }
        model.historyPageSize = 100
        model.appSessionRegistered()
        let old = makeMessage(id: "msg-old", seq: 1, tsMs: 1_000, role: .operator, text: "Old")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-0",
                items: [],
                lastSeq: 0,
                state: makeState(lastSeq: 0),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-a", item: old)],
                sessionDividers: [makeDivider(sessionId: "gen:gen-a", startedAtMs: 900, generationId: "gen-a")],
                nextCursor: "before-old"
            )),
            requestId: "hist-1"
        )

        // The app missed gen-1 and gen-2 and reconnects into gen-3.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-3",
                items: [],
                lastSeq: 0,
                state: makeState(lastSeq: 0),
                inProgress: nil
            )),
            requestId: nil
        )
        XCTAssertEqual(requests.count, 2)
        XCTAssertEqual(requests[1].limit, 25)

        let newest = makeMessage(id: "msg-new", seq: 1, tsMs: 5_000, role: .coordinator, text: "Newest")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-3", item: newest)],
                sessionDividers: [],
                nextCursor: "gap-cursor"
            )),
            requestId: "hist-2"
        )
        XCTAssertEqual(requests.count, 3, "no overlap with loaded history: keep paging the refresh")
        XCTAssertEqual(requests[2].cursor, "gap-cursor")
        XCTAssertEqual(requests[2].limit, 100)

        let missed = makeMessage(id: "msg-missed", seq: 1, tsMs: 3_000, role: .coordinator, text: "Missed")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [
                    makeHistorical(sessionId: "gen:gen-2", item: missed),
                    makeHistorical(sessionId: "gen:gen-a", item: old),
                ],
                sessionDividers: [],
                nextCursor: "before-old"
            )),
            requestId: "hist-3"
        )
        XCTAssertEqual(requests.count, 3, "the page overlapped loaded history, so the gap is closed")
        XCTAssertTrue(model.historyItems.contains { $0.itemUid == "gen:gen-2:msg-missed" })
        XCTAssertEqual(model.historyNextCursor, "before-old")
    }

    func testInterruptedGapRefreshKeepsMissingGenerationsReachable() {
        for disconnect in [false, true] {
            let model = CoordinatorChatModel()
            var requests: [(cursor: String?, limit: UInt32)] = []
            model.fetch = { _ in "fetch-1" }
            model.fetchHistory = { cursor, _, limit in
                requests.append((cursor, limit))
                return "hist-\(requests.count)"
            }
            model.historyPageSize = 100
            model.appSessionRegistered()
            let old = makeMessage(id: "msg-old", seq: 1, tsMs: 1_000, role: .operator, text: "Old")
            model.apply(
                .fetch(CoordinatorChatFetchOutcome(
                    generation: "gen-0",
                    items: [],
                    lastSeq: 0,
                    state: makeState(lastSeq: 0),
                    inProgress: nil
                )),
                requestId: "fetch-1"
            )
            model.apply(
                .history(CoordinatorChatHistoryPage(
                    items: [makeHistorical(sessionId: "gen:gen-a", item: old)],
                    sessionDividers: [makeDivider(sessionId: "gen:gen-a", startedAtMs: 900, generationId: "gen-a")],
                    nextCursor: "before-old"
                )),
                requestId: "hist-1"
            )

            // The app missed gen-1 and gen-2 and reconnects into gen-3.
            model.apply(
                .fetch(CoordinatorChatFetchOutcome(
                    generation: "gen-3",
                    items: [],
                    lastSeq: 0,
                    state: makeState(lastSeq: 0),
                    inProgress: nil
                )),
                requestId: nil
            )
            XCTAssertEqual(requests.count, 2)
            XCTAssertEqual(requests[1].limit, 25)

            let newest = makeMessage(id: "msg-new", seq: 1, tsMs: 5_000, role: .coordinator, text: "Newest")
            model.apply(
                .history(CoordinatorChatHistoryPage(
                    items: [makeHistorical(sessionId: "gen:gen-3", item: newest)],
                    sessionDividers: [],
                    nextCursor: "gap-cursor"
                )),
                requestId: "hist-2"
            )
            XCTAssertEqual(requests.count, 3, "no overlap with loaded history: keep paging the refresh")
            XCTAssertEqual(requests[2].cursor, "gap-cursor")
            XCTAssertEqual(requests[2].limit, 100)

            if disconnect {
                model.connectionLost()
                model.appSessionRegistered()
            } else {
                XCTAssertTrue(model.handleRequestError("Offline", requestId: "hist-3"))
            }
            XCTAssertEqual(model.historyNextCursor, "gap-cursor")
            model.apply(.fetch(CoordinatorChatFetchOutcome(
                generation: "gen-4", items: [], lastSeq: 0,
                state: makeState(lastSeq: 0), inProgress: nil
            )), requestId: nil)
            model.apply(.history(CoordinatorChatHistoryPage(
                items: [makeHistorical(sessionId: "gen:gen-3", item: newest)],
                sessionDividers: [], nextCursor: "gap-cursor"
            )), requestId: "hist-\(requests.count)")
            XCTAssertEqual(model.historyNextCursor, "gap-cursor", "an overlapping newest page must not hide the gap")
            XCTAssertTrue(model.loadOlderHistoryIfNeeded())
            XCTAssertEqual(requests.last?.cursor, "gap-cursor")
            let recoveryRequestId = "hist-\(requests.count)"
            let missed = makeMessage(id: "msg-missed", seq: 1, tsMs: 3_000, role: .coordinator, text: "Missed")
            model.apply(
                .history(CoordinatorChatHistoryPage(
                    items: [
                        makeHistorical(sessionId: "gen:gen-2", item: missed),
                        makeHistorical(sessionId: "gen:gen-a", item: old),
                    ],
                    sessionDividers: [],
                    nextCursor: "before-old"
                )),
                requestId: recoveryRequestId
            )
            XCTAssertTrue(model.historyItems.contains { $0.itemUid == "gen:gen-2:msg-missed" })
            XCTAssertEqual(model.historyNextCursor, "before-old")
        }
    }

    func testRolloverQueuesRefreshBehindPendingHistoryPage() {
        let model = CoordinatorChatModel()
        var requests: [String?] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, _ in
            requests.append(cursor)
            return "hist-\(requests.count)"
        }
        model.appSessionRegistered()
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "gen-1", items: [], lastSeq: 0,
            state: makeState(lastSeq: 0), inProgress: nil
        )), requestId: "fetch-1")
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2", update: .state(makeState(phase: .starting, lastSeq: 0))
        ))
        XCTAssertEqual(requests.count, 1)
        model.apply(.history(CoordinatorChatHistoryPage(
            items: [], sessionDividers: [], nextCursor: nil
        )), requestId: "hist-1")
        XCTAssertEqual(requests.count, 2, "rollover refresh resumes after the pending page settles")
        XCTAssertNil(requests[1])
    }

    func testRolloverArchivalKeepsAuthoritativeTurnMetadataAndNoSpuriousCompactionDivider() {
        let model = CoordinatorChatModel()
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { _, _, _ in "hist-x" }
        model.appSessionRegistered()
        var first = makeMessage(id: "msg-1", seq: 1, tsMs: 1_000, role: .operator, text: "One")
        guard case var .message(message) = first.kind else { return XCTFail("Expected message") }
        message.images = [CoordinatorChatMessageImage(
            path: "images/live.png", mimeType: "image/png", filename: nil, byteLen: 10, pixelWidth: 1, pixelHeight: 1
        )]
        first = CoordinatorChatItem(id: first.id, seq: first.seq, updatedSeq: first.updatedSeq,
            tsMs: first.tsMs, kind: .message(message))
        message.images = [CoordinatorChatMessageImage(
            path: "coordinator-chat-media/durable.png", mimeType: "image/png",
            filename: nil, byteLen: 10, pixelWidth: 1, pixelHeight: 1
        )]
        let archivedFirst = CoordinatorChatItem(id: first.id, seq: first.seq, updatedSeq: first.updatedSeq,
            tsMs: first.tsMs, kind: .message(message))
        let second = makeMessage(id: "msg-2", seq: 2, tsMs: 1_100, role: .coordinator, text: "Two")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [first, second],
                lastSeq: 2,
                state: makeState(lastSeq: 2),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [
                    makeHistorical(sessionId: "gen:gen-1", turnSeq: 1, item: archivedFirst, productIds: ["prod_a"], primaryProductId: "prod_a"),
                    makeHistorical(sessionId: "gen:gen-1", turnSeq: 2, item: second, compactionBefore: true),
                ],
                sessionDividers: [makeDivider(sessionId: "gen:gen-1", startedAtMs: 900, generationId: "gen-1")],
                nextCursor: nil
            )),
            requestId: nil
        )

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .state(makeState(phase: .starting, lastSeq: 0))
        ))

        let merged = Dictionary(uniqueKeysWithValues: model.historyItems.map { ($0.itemUid, $0) })
        guard case let .message(archivedMessage) = merged["gen:gen-1:msg-1"]?.item.kind else {
            return XCTFail("Expected archived message")
        }
        XCTAssertEqual(archivedMessage.images.first?.path, "coordinator-chat-media/durable.png")
        XCTAssertEqual(merged["gen:gen-1:msg-1"]?.turnUid, "gen:gen-1:turn:1")
        XCTAssertEqual(merged["gen:gen-1:msg-1"]?.productIds, ["prod_a"])
        XCTAssertEqual(merged["gen:gen-1:msg-1"]?.primaryProductId, "prod_a")
        XCTAssertEqual(merged["gen:gen-1:msg-2"]?.compactionBefore, true)

        let ids = model.timelineEntries.map(\.id)
        XCTAssertFalse(ids.contains("compaction-divider:gen:gen-1:msg-1"))
        XCTAssertTrue(ids.contains("compaction-divider:gen:gen-1:msg-2"))
    }

    func testTimelineSegmentIdsStayStableOnHistoricalPrependAndLiveAppend() {
        let s1Older = CoordinatorChatTimelineEntry.item(CoordinatorChatTimelineItem(
            id: "gen:s1:m1", sessionId: "gen:s1", generationId: "s1",
            item: makeMessage(id: "m1", seq: 1, tsMs: 100, role: .operator, text: "Older"),
            isLive: false
        ))
        let s1Newer = CoordinatorChatTimelineEntry.item(CoordinatorChatTimelineItem(
            id: "gen:s1:m2", sessionId: "gen:s1", generationId: "s1",
            item: makeMessage(id: "m2", seq: 2, tsMs: 200, role: .coordinator, text: "Newer"),
            isLive: false
        ))
        let divider = CoordinatorChatTimelineEntry.sessionDivider(
            makeDivider(sessionId: "gen:s2", startedAtMs: 300, generationId: "s2")
        )
        let s2First = CoordinatorChatTimelineEntry.item(CoordinatorChatTimelineItem(
            id: "gen:s2:m1", sessionId: "gen:s2", generationId: "s2",
            item: makeMessage(id: "m1", seq: 1, tsMs: 301, role: .operator, text: "Live 1"),
            isLive: true
        ))
        let s2Second = CoordinatorChatTimelineEntry.item(CoordinatorChatTimelineItem(
            id: "gen:s2:m2", sessionId: "gen:s2", generationId: "s2",
            item: makeMessage(id: "m2", seq: 2, tsMs: 302, role: .coordinator, text: "Live 2"),
            isLive: true
        ))

        let before = CoordinatorChatTimelineSegment.segments(of: [s1Newer, divider, s2First]).map(\.id)
        let afterPrependAndAppend = CoordinatorChatTimelineSegment.segments(
            of: [s1Older, s1Newer, divider, s2First, s2Second]
        ).map(\.id)

        XCTAssertEqual(before, afterPrependAndAppend)
    }

    // MARK: - AppKit Scroll-Back Anchor Preservation

    func testScrollingNearTopTriggersPaginationAndPreservesAnchorWithoutViewportJump() throws {
        let model = CoordinatorChatModel()
        var historyCursorCalls: [String?] = []
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, _, _ in
            historyCursorCalls.append(cursor)
            return "hist-\(historyCursorCalls.count)"
        }

        let initialLiveItems = (1...25).map { idx in
            makeMessage(
                id: "live-\(idx)",
                seq: UInt64(idx),
                tsMs: UInt64(2_000_000 + idx * 100),
                role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                text: "Live session message \(idx) with enough words to give each row realistic height in the chat pane."
            )
        }
        let initialHistoryItems = (1...15).map { idx in
            makeHistorical(
                sessionId: "gen:gen-prev",
                turnSeq: idx,
                item: makeMessage(
                    id: "prev-\(idx)",
                    seq: UInt64(idx),
                    tsMs: UInt64(1_000_000 + idx * 100),
                    role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Previous session message \(idx) retained across coordinator context rotation."
                )
            )
        }

        model.loadCrossSessionFixture(
            historyItems: initialHistoryItems,
            sessionDividers: [
                makeDivider(
                    sessionId: "gen:gen-prev",
                    driver: "claude",
                    startedAtMs: 999_000,
                    generationId: "gen-prev"
                ),
                makeDivider(
                    sessionId: "gen:gen-live",
                    driver: "claude",
                    startedAtMs: 1_999_000,
                    generationId: "gen-live",
                    handoffWriteId: "hw-rotate",
                    startReason: "recreate_context_size_rotation"
                ),
            ],
            nextCursor: "1000100:1:gen:gen-prev:prev-1",
            liveGeneration: "gen-live",
            liveItems: initialLiveItems,
            state: makeState(lastSeq: 25)
        )

        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(
            rootView: HostedCoordinatorChatPanel(model: model)
                .environment(\.coordinatorChatRenderProbe, probe)
        )
        host.sizingOptions = []
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)

        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        XCTAssertEqual(probe.isFollowing?(), true)

        // Scroll upward all the way near the top so near-top pagination fires.
        for _ in 0..<25 {
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 240)
            settle(host)
            if !historyCursorCalls.isEmpty { break }
        }

        XCTAssertEqual(probe.isFollowing?(), false, "scrolling up into history must unpin tail-follow")
        XCTAssertEqual(historyCursorCalls, ["1000100:1:gen:gen-prev:prev-1"])
        XCTAssertTrue(model.isLoadingOlderHistory)

        let heightBefore = try XCTUnwrap(scroll.documentView?.frame.height)
        let offsetBefore = scroll.contentView.bounds.minY
        let distanceFromBottomBefore = heightBefore - offsetBefore
        XCTAssertLessThanOrEqual(offsetBefore, CoordinatorChatFollowState.topLoadThreshold + 40)

        // Deliver an older page of 25 messages from an earlier session.
        let olderItems = (1...25).map { idx in
            makeHistorical(
                sessionId: "gen:gen-older",
                turnSeq: idx,
                item: makeMessage(
                    id: "older-\(idx)",
                    seq: UInt64(idx),
                    tsMs: UInt64(500_000 + idx * 100),
                    role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Older archived session message \(idx) loaded transparently when scrolling near the top."
                )
            )
        }
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: olderItems,
                sessionDividers: [
                    makeDivider(
                        sessionId: "gen:gen-older",
                        driver: "codex",
                        startedAtMs: 499_000,
                        generationId: "gen-older"
                    ),
                ],
                nextCursor: nil
            )),
            requestId: "hist-1"
        )
        settle(host)

        let heightAfter = try XCTUnwrap(scroll.documentView?.frame.height)
        let offsetAfter = scroll.contentView.bounds.minY
        let distanceFromBottomAfter = heightAfter - offsetAfter

        XCTAssertEqual(probe.isFollowing?(), false, "prepending older history must keep reader unpinned")
        XCTAssertGreaterThan(heightAfter, heightBefore + 500, "prepended history page must grow document height")
        XCTAssertGreaterThan(offsetAfter, offsetBefore + 500, "scroll offset must shift down to keep anchor steady")
        XCTAssertLessThanOrEqual(
            abs(distanceFromBottomAfter - distanceFromBottomBefore),
            40,
            "viewport anchor distance from bottom must remain stable across history prepend (before=\(distanceFromBottomBefore), after=\(distanceFromBottomAfter))"
        )
    }

    func testTimelineSegmentsMountMultiScreenMarkdownWhileKeepingOrdinaryRunsLazy() {
        let multiScreenUnderFourKB = (1...45).map { idx in
            "- Multi-list item \(idx) with markdown structure"
        }.joined(separator: "\n")
        XCTAssertLessThan(multiScreenUnderFourKB.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        var items: [CoordinatorChatItem] = (1...20).map { idx in
            makeMessage(id: "mid-\(idx)", seq: UInt64(idx), tsMs: UInt64(idx * 10), role: .coordinator, text: "Mid \(idx)")
        }
        items.append(makeMessage(id: "tall-md", seq: 60, tsMs: 900, role: .coordinator, text: multiScreenUnderFourKB))
        items += (1...4).map { idx in
            makeMessage(id: "tail-\(idx)", seq: UInt64(70 + idx), tsMs: UInt64(1_000 + idx * 10), role: .coordinator, text: "Tail \(idx)")
        }

        let entries = items.map { item in
            CoordinatorChatTimelineEntry.item(CoordinatorChatTimelineItem(
                id: item.id,
                sessionId: "gen:live",
                generationId: "live",
                item: item,
                isLive: true
            ))
        }
        let segments = CoordinatorChatTimelineSegment.segments(of: entries)
        XCTAssertEqual(
            segments.map(\.id),
            [
                "lazy-start-mid-1",
                "mounted-tall-md",
                "lazy-start-tail-1",
            ],
            "Multi-screen markdown messages under 4 KB must stay mounted while ordinary runs remain lazy"
        )
    }

    func testIdleTranscriptWithLargeMessagesAndBackgroundAgentNeverJumpsOrOscillates() throws {
        let longestCollapsibleUserText = "# Full specification\n\n"
            + (1...210).map { idx in
                "- Requirement \(idx): preserve scroll offset stability across cross-session history, lazy segments, mounted oversized messages, and background agent activity."
            }.joined(separator: "\n")
        XCTAssertGreaterThan(longestCollapsibleUserText.utf8.count, 18_000)

        let largeUserText = "# Detailed context\n\n"
            + (1...80).map { idx in
                "- Context item \(idx): verify cross-session scroll stability across mounted markdown rows and lazy runs."
            }.joined(separator: "\n")
        XCTAssertGreaterThan(largeUserText.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let oversizedTableReply = CoordinatorChatGrowingRowsFixture.reply(42, sections: 12)
        XCTAssertGreaterThan(oversizedTableReply.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let oversizedMultiListReply = (1...17).map { section in
            "### Section \(section): coordinator findings\n\n"
                + "1. Verified workspace state and inspected recent commits.\n"
                + "   - Detail A with `inline code` wrapping across the chat column.\n"
                + "   - Detail B with `CoordinatorChatFollowState` trace correlation.\n"
                + "2. Next items queued for background verification.\n\n"
        }.joined()
        XCTAssertGreaterThan(oversizedMultiListReply.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let subFourKBManyLineReply = (1...11).map { section in
            "### Analysis \(section)\n\n"
                + "1. First finding with `inline_identifier`:\n"
                + "   - Sub-bullet one wrapping across the chat column width.\n"
                + "   - Sub-bullet two wrapping across the chat column width.\n"
                + "   - Sub-bullet three wrapping across the chat column width.\n"
                + "2. Second finding:\n"
                + "   - Action item A.\n"
                + "   - Action item B.\n\n"
        }.joined()
        XCTAssertLessThan(subFourKBManyLineReply.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let fiveSectionTableReply = CoordinatorChatGrowingRowsFixture.reply(99, sections: 5)
        XCTAssertLessThan(fiveSectionTableReply.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let threeSectionLazyReply = CoordinatorChatGrowingRowsFixture.reply(77, sections: 3)
        XCTAssertLessThan(threeSectionLazyReply.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

        let startedMs = UInt64(Date().timeIntervalSince1970 * 1_000) - 45_000
        var liveItems: [CoordinatorChatItem] = []
        var seq: UInt64 = 0
        func nextSeq() -> UInt64 {
            seq += 1
            return seq
        }

        liveItems.append(makeMessage(
            id: "live-longest-user-1", seq: nextSeq(), tsMs: startedMs,
            role: .operator, text: longestCollapsibleUserText
        ))
        let bgLazyAgentSeq = nextSeq()
        for idx in 1...24 {
            if idx == 12 {
                liveItems.append(CoordinatorChatItem(
                    id: "bg-agent-lazy", seq: bgLazyAgentSeq, updatedSeq: bgLazyAgentSeq, tsMs: startedMs + 120,
                    kind: .agent(CoordinatorChatAgentItem(
                        sessionId: "bg-sess-lazy", name: "Check lazy run stability", status: .running,
                        parentSessionId: nil, endedTsMs: nil, latestActivity: "Scanning targets", launchMode: .background
                    ))
                ))
            }
            let s = nextSeq()
            liveItems.append(CoordinatorChatItem(
                id: "live-t1-tool-\(idx)", seq: s, updatedSeq: s, tsMs: startedMs + UInt64(idx * 10),
                kind: .toolCall(CoordinatorChatToolCallItem(
                    toolCallId: "live-t1-tool-\(idx)", blockedByAutoMode: false, status: .completed,
                    title: "Read file \(idx)", toolKind: .read, input: "path \(idx)",
                    nonExecutionKind: nil, output: "ok", parentToolCallId: nil, toolName: "Read"
                ))
            ))
        }
        liveItems.append(makeMessage(
            id: "live-multilist-1", seq: nextSeq(), tsMs: startedMs + 400,
            role: .coordinator, text: oversizedMultiListReply
        ))
        let bgAgentSeq = nextSeq()
        liveItems.append(CoordinatorChatItem(
            id: "bg-agent", seq: bgAgentSeq, updatedSeq: bgAgentSeq, tsMs: startedMs + 500,
            kind: .agent(CoordinatorChatAgentItem(
                sessionId: "bg-sess-1", name: "Audit scroll geometry", status: .running,
                parentSessionId: nil, endedTsMs: nil, latestActivity: "Running checks", launchMode: .background
            ))
        ))
        liveItems.append(makeMessage(
            id: "live-large-user-2", seq: nextSeq(), tsMs: startedMs + 600,
            role: .operator, text: largeUserText
        ))
        liveItems.append(makeMessage(
            id: "live-table-2", seq: nextSeq(), tsMs: startedMs + 700,
            role: .coordinator, text: oversizedTableReply
        ))
        for idx in 1...50 {
            let s = nextSeq()
            if idx == 25 {
                liveItems.append(makeMessage(
                    id: "live-lazy-3sec", seq: s, tsMs: startedMs + 800 + UInt64(idx * 10),
                    role: .coordinator, text: threeSectionLazyReply
                ))
            } else if idx == 50 {
                liveItems.append(makeMessage(
                    id: "live-sub4k-manyline", seq: s, tsMs: startedMs + 800 + UInt64(idx * 10),
                    role: .coordinator, text: subFourKBManyLineReply
                ))
            } else {
                liveItems.append(CoordinatorChatItem(
                    id: "live-tail-tool-\(idx)", seq: s, updatedSeq: s, tsMs: startedMs + 800 + UInt64(idx * 10),
                    kind: .toolCall(CoordinatorChatToolCallItem(
                        toolCallId: "live-tail-tool-\(idx)", blockedByAutoMode: false, status: .completed,
                        title: "Check target \(idx)", toolKind: .execute, input: "cmd \(idx)",
                        nonExecutionKind: nil, output: "pass", parentToolCallId: nil, toolName: "Bash"
                    ))
                ))
            }
        }
        let endInitialSeq = nextSeq()
        liveItems.append(CoordinatorChatItem(
            id: "live-end-init", seq: endInitialSeq, updatedSeq: endInitialSeq, tsMs: startedMs + 1_500,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn"
            ))
        ))

        let model = CoordinatorChatModel(publishInterval: .zero)
        var fetchReqId: String?
        var histReqIds: [(id: String, cursor: String?)] = []
        model.fetch = { _ in
            let id = "fetch-init"
            fetchReqId = id
            return id
        }
        model.fetchHistory = { cursor, _, _ in
            let id = "hist-\(histReqIds.count + 1)"
            histReqIds.append((id, cursor))
            return id
        }

        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(
            rootView: HostedCoordinatorChatPanel(model: model)
                .environment(\.coordinatorChatRenderProbe, probe)
        )
        host.sizingOptions = []
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 440, height: 680),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        defer { window.contentView = nil }

        model.appSessionRegistered()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-live",
                items: liveItems,
                lastSeq: seq,
                state: makeState(phase: .idle, lastSeq: seq),
                inProgress: nil
            )),
            requestId: fetchReqId
        )
        settle(host)

        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        XCTAssertEqual(probe.isFollowing?(), true)
        XCTAssertLessThanOrEqual(document.frame.height - scroll.contentView.bounds.maxY, 2)

        // Phase 1: Delayed initial FetchHistory prepend arriving after the live
        // transcript is already rendered and pinned at the bottom must not flash
        // older messages onto the viewport.
        var maxPinnedPrependGap: CGFloat = 0
        let prependObserver = NotificationCenter.default.addObserver(
            forName: NSView.boundsDidChangeNotification,
            object: scroll.contentView,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                let gap = max(0, document.frame.height - scroll.contentView.bounds.maxY)
                maxPinnedPrependGap = max(maxPinnedPrependGap, gap)
            }
        }
        let histPage1: [CoordinatorChatHistoricalItem] = (1...30).map { idx in
            let text = idx == 5 ? longestCollapsibleUserText
                : (idx == 18 ? oversizedMultiListReply : "Archived session row \(idx) from previous generation.")
            let item = makeMessage(
                id: "prev-\(idx)",
                seq: UInt64(idx),
                tsMs: startedMs - 100_000 + UInt64(idx * 100),
                role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                text: text
            )
            return makeHistorical(sessionId: "gen:gen-prev", turnSeq: idx, item: item)
        }
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: histPage1,
                sessionDividers: [
                    makeDivider(sessionId: "gen:gen-prev", startedAtMs: startedMs - 120_000, generationId: "gen-prev"),
                    makeDivider(sessionId: "gen:gen-live", startedAtMs: startedMs - 1_000, generationId: "gen-live"),
                ],
                nextCursor: "cursor-older-1"
            )),
            requestId: histReqIds.first?.id
        )
        settle(host)
        NotificationCenter.default.removeObserver(prependObserver)
        XCTAssertEqual(probe.isFollowing?(), true)
        XCTAssertLessThanOrEqual(
            maxPinnedPrependGap,
            20,
            "Prepending older history while pinned at bottom must not flash older rows (maxGap=\(maxPinnedPrependGap))"
        )

        // Phase 2: Stream and finalize an oversized reply, append an external
        // notification turn ending with a multi-table reply + Turn ended, settle,
        // and verify idle background-agent updates never move the scroll offset.
        let streamBytes = Array(oversizedMultiListReply.utf8)
        var offset = 0
        while offset < streamBytes.count {
            let end = min(streamBytes.count, offset + 900)
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .delta(CoordinatorChatMessageDelta(
                    itemId: "live-streamed-reply",
                    seq: nextSeq(),
                    offset: offset,
                    text: String(decoding: streamBytes[offset..<end], as: UTF8.self)
                ))
            ))
            RunLoop.current.run(until: Date().addingTimeInterval(0.015))
            offset = end
        }
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(makeMessage(
                id: "live-streamed-reply", seq: nextSeq(), tsMs: startedMs + 4_000,
                role: .coordinator, text: oversizedMultiListReply
            ))
        ))
        let endStreamSeq = nextSeq()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(CoordinatorChatItem(
                id: "live-end-stream", seq: endStreamSeq, updatedSeq: endStreamSeq, tsMs: startedMs + 4_050,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn"
                ))
            ))
        ))
        let extBoundarySeq = nextSeq()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(CoordinatorChatItem(
                id: "live-ext-boundary", seq: extBoundarySeq, updatedSeq: extBoundarySeq, tsMs: startedMs + 4_100,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: true, error: nil, origin: .taskNotification, stopReason: "end_turn",
                    originDetail: "<task-notification><status>completed</status></task-notification>"
                ))
            ))
        ))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(makeMessage(
                id: "live-ext-reply", seq: nextSeq(), tsMs: startedMs + 4_150,
                role: .coordinator, text: fiveSectionTableReply
            ))
        ))
        let finalTurnEndSeq = nextSeq()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(CoordinatorChatItem(
                id: "live-end-final", seq: finalTurnEndSeq, updatedSeq: finalTurnEndSeq, tsMs: startedMs + 4_200,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn"
                ))
            ))
        ))
        settle(host)

        let idleBaselineMinY = scroll.contentView.bounds.minY
        let idleBaselineDocH = document.frame.height
        let idleScrollVersion = model.scrollVersion
        let idleCommandsBefore = probe.scrollCommands
        XCTAssertLessThanOrEqual(idleBaselineDocH - scroll.contentView.bounds.maxY, 2)

        var idleOffsets: [CGFloat] = [idleBaselineMinY]
        var idleDocHeights: [CGFloat] = [idleBaselineDocH]
        var maxIdleBottomGap: CGFloat = max(0, idleBaselineDocH - scroll.contentView.bounds.maxY)
        let idleBoundsObserver = NotificationCenter.default.addObserver(
            forName: NSView.boundsDidChangeNotification,
            object: scroll.contentView,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                idleOffsets.append(scroll.contentView.bounds.minY)
                let gap = max(0, document.frame.height - scroll.contentView.bounds.maxY)
                maxIdleBottomGap = max(maxIdleBottomGap, gap)
            }
        }
        let idleFrameObserver = NotificationCenter.default.addObserver(
            forName: NSView.frameDidChangeNotification,
            object: document,
            queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                idleDocHeights.append(document.frame.height)
                let gap = max(0, document.frame.height - scroll.contentView.bounds.maxY)
                maxIdleBottomGap = max(maxIdleBottomGap, gap)
            }
        }

        for tick in 1...16 {
            let sAgent = nextSeq()
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .item(CoordinatorChatItem(
                    id: "bg-agent", seq: bgAgentSeq, updatedSeq: sAgent, tsMs: startedMs + 500,
                    kind: .agent(CoordinatorChatAgentItem(
                        sessionId: "bg-sess-1", name: "Audit scroll geometry", status: .running,
                        parentSessionId: nil, endedTsMs: nil,
                        latestActivity: tick.isMultiple(of: 2) ? "Inspecting target \(tick)" : "Running verification pass \(tick)",
                        launchMode: .background
                    ))
                ))
            ))
            let sLazyAgent = nextSeq()
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .item(CoordinatorChatItem(
                    id: "bg-agent-lazy", seq: bgLazyAgentSeq, updatedSeq: sLazyAgent, tsMs: startedMs + 120,
                    kind: .agent(CoordinatorChatAgentItem(
                        sessionId: "bg-sess-lazy", name: "Check lazy run stability", status: .running,
                        parentSessionId: nil, endedTsMs: nil,
                        latestActivity: "Lazy run tick \(tick)",
                        launchMode: .background
                    ))
                ))
            ))
            let sChild = nextSeq()
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .item(CoordinatorChatItem(
                    id: "bg-child-\(tick)", seq: sChild, updatedSeq: sChild, tsMs: startedMs + 500 + UInt64(tick),
                    kind: .toolCall(CoordinatorChatToolCallItem(
                        toolCallId: "bg-child-\(tick)", blockedByAutoMode: false, status: .completed,
                        title: "Subagent tool \(tick)", toolKind: .read, input: nil,
                        nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Read",
                        agentSessionId: "bg-sess-1"
                    ))
                ))
            ))
            let stateWithUsage = CoordinatorChatConnectionState(
                authState: .authenticated, cancelRequested: false, lastSeq: seq, phase: .idle,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: nil, agentVersion: nil, mode: nil, model: nil, sessionId: nil,
                usage: CoordinatorChatUsage(size: 200_000, used: UInt64(40_000 + tick * 250))
            )
            model.apply(CoordinatorChatTopicEvent(generation: "gen-live", update: .state(stateWithUsage)))
            RunLoop.current.run(until: Date().addingTimeInterval(0.03))
            host.layoutSubtreeIfNeeded()
        }
        NotificationCenter.default.removeObserver(idleBoundsObserver)
        NotificationCenter.default.removeObserver(idleFrameObserver)

        XCTAssertEqual(probe.isFollowing?(), true)
        XCTAssertEqual(model.scrollVersion, idleScrollVersion, "Idle background updates must not bump scrollVersion")
        XCTAssertEqual(probe.scrollCommands, idleCommandsBefore, "Idle background updates must not issue scroll commands")
        XCTAssertLessThanOrEqual(
            (idleOffsets.max() ?? idleBaselineMinY) - (idleOffsets.min() ?? idleBaselineMinY),
            1.0,
            "Idle transcript scroll offset jumped during background agent activity: \(idleOffsets)"
        )
        XCTAssertLessThanOrEqual(
            (idleDocHeights.max() ?? idleBaselineDocH) - (idleDocHeights.min() ?? idleBaselineDocH),
            1.0,
            "Idle transcript document height jumped during background agent activity: \(idleDocHeights)"
        )
        XCTAssertLessThanOrEqual(maxIdleBottomGap, 2.0, "Idle transcript moved away from bottom: maxGap=\(maxIdleBottomGap)")

        // Phase 3: Scroll up into history to trigger pagination, return via
        // Jump to latest, and verify resting at bottom does not oscillate.
        for _ in 0..<25 {
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 2_200)
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
            if histReqIds.count >= 2 { break }
        }
        XCTAssertEqual(probe.isFollowing?(), false)
        XCTAssertGreaterThanOrEqual(histReqIds.count, 2, "Scrolling into history must request the older page")
        let olderRequest = try XCTUnwrap(histReqIds.dropFirst().last)
        do {
            let olderPage = (1...20).map { idx in
                makeHistorical(
                    sessionId: "gen:gen-oldest",
                    turnSeq: idx,
                    item: makeMessage(
                        id: "oldest-\(idx)",
                        seq: UInt64(idx),
                        tsMs: startedMs - 300_000 + UInt64(idx * 100),
                        role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                        text: idx == 10 ? oversizedMultiListReply : "Oldest session row \(idx)."
                    )
                )
            }
            model.apply(
                .history(CoordinatorChatHistoryPage(
                    items: olderPage,
                    sessionDividers: [makeDivider(sessionId: "gen:gen-oldest", startedAtMs: startedMs - 310_000, generationId: "gen-oldest")],
                    nextCursor: nil
                )),
                requestId: olderRequest.id
            )
        }
        settle(host)

        // Observe both geometry notifications before the press, including every
        // layout pass in settle(). Ignore only the intentional trip to bottom.
        var reachedBottom = false
        var returnOffsets: [CGFloat] = []
        var returnDocHeights: [CGFloat] = []
        var maxTransitionGap: CGFloat = 0
        var postReturnOffsets: [CGFloat] = []
        var maxReturnGap: CGFloat = 0
        var returnSettled = false
        func sampleReturn() {
            let gap = max(0, document.frame.height - scroll.contentView.bounds.maxY)
            if returnSettled {
                postReturnOffsets.append(scroll.contentView.bounds.minY)
                maxReturnGap = max(maxReturnGap, gap)
            }
            if gap <= 2 { reachedBottom = true }
            if reachedBottom {
                returnOffsets.append(scroll.contentView.bounds.minY)
                returnDocHeights.append(document.frame.height)
                maxTransitionGap = max(maxTransitionGap, gap)
            }
        }
        let returnObservers = [
            (NSView.boundsDidChangeNotification, scroll.contentView as NSView),
            (NSView.frameDidChangeNotification, document),
        ].map { name, view in
            NotificationCenter.default.addObserver(forName: name, object: view, queue: .main) { _ in
                MainActor.assumeIsolated { sampleReturn() }
            }
        }
        defer { returnObservers.forEach(NotificationCenter.default.removeObserver) }
        try AccessibilityTestHelpers.withAccessibilityTree {
            let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
        }
        settle(host)
        sampleReturn()
        XCTAssertTrue(reachedBottom, "Jump to latest must reach the bottom")
        XCTAssertEqual(probe.isFollowing?(), true)

        let returnedMinY = scroll.contentView.bounds.minY
        returnSettled = true
        sampleReturn()
        for tick in 1...10 {
            let sAgent = nextSeq()
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .item(CoordinatorChatItem(
                    id: "bg-agent", seq: bgAgentSeq, updatedSeq: sAgent, tsMs: startedMs + 500,
                    kind: .agent(CoordinatorChatAgentItem(
                        sessionId: "bg-sess-1", name: "Audit scroll geometry", status: .running,
                        parentSessionId: nil, endedTsMs: nil,
                        latestActivity: "Post-return check \(tick)",
                        launchMode: .background
                    ))
                ))
            ))
            RunLoop.current.run(until: Date().addingTimeInterval(0.03))
            host.layoutSubtreeIfNeeded()
        }
        sampleReturn()
        XCTAssertLessThanOrEqual(maxTransitionGap, 2, "After first reaching bottom, the return must never leave it")
        XCTAssertLessThanOrEqual(
            (returnOffsets.max() ?? returnedMinY) - (returnOffsets.min() ?? returnedMinY), 1,
            "Return transition must not reverse or repeat movement after reaching bottom: \(returnOffsets), heights: \(returnDocHeights)"
        )

        XCTAssertLessThanOrEqual(
            (postReturnOffsets.max() ?? returnedMinY) - (postReturnOffsets.min() ?? returnedMinY),
            1.0,
            "Returning to bottom must not oscillate while idle: \(postReturnOffsets)"
        )
        XCTAssertLessThanOrEqual(maxReturnGap, 2.0, "Transcript must stay pinned at bottom after Jump to latest")
    }
}
