import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatThreadFilterTests: XCTestCase {
    private func message(
        id: String,
        seq: UInt64,
        role: CoordinatorChatMessageRole,
        text: String,
        tsMs: UInt64 = 1_000,
        clientMessageId: String? = nil
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: tsMs,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: clientMessageId, messageId: nil, sender: nil
            ))
        )
    }

    private func historical(
        sessionId: String,
        item: CoordinatorChatItem,
        turnSeq: Int = 1
    ) -> CoordinatorChatHistoricalItem {
        CoordinatorChatHistoricalItem(
            itemUid: "\(sessionId):\(item.id)",
            sessionId: sessionId,
            turnUid: "\(sessionId):turn:\(turnSeq)",
            createdAtMs: item.tsMs,
            item: item,
            itemSeq: item.seq
        )
    }

    private func divider(sessionId: String, startedAtMs: UInt64, generationId: String? = nil) -> CoordinatorChatSessionDivider {
        CoordinatorChatSessionDivider(
            sessionId: sessionId,
            driver: "claude",
            sourceKind: "chat_generation",
            startedAtMs: startedAtMs,
            generationId: generationId
        )
    }

    private func thread(
        _ id: String,
        title: String? = nil,
        product: String = "prod_a",
        products: [String] = [],
        status: CoordinatorThreadStatus = .active,
        reportedAt: UInt64? = nil,
        lastSeenAt: UInt64? = nil
    ) -> CoordinatorThreadSummary {
        CoordinatorThreadSummary(
            id: id,
            primaryProductId: product,
            title: title ?? id,
            status: status,
            lastActivityAtMs: 100,
            reportedAtMs: reportedAt,
            lastSeenAtMs: lastSeenAt,
            productIds: products.isEmpty ? [product] : products
        )
    }

    private func permissionItem(id: String = "perm-1", seq: UInt64 = 9) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: 9_000,
            kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "req-\(id)",
                options: [
                    CoordinatorChatPermissionOption(optionId: "allow-once", optionKind: .allowOnce, name: "Yes"),
                ],
                resolution: .pending,
                title: "touch probe.txt",
                toolKind: .execute,
                input: "touch probe.txt",
                toolCallId: "toolu_1"
            ))
        )
    }

    private func connectedModel() -> (CoordinatorChatModel, HistoryRecorder) {
        let model = CoordinatorChatModel()
        let recorder = HistoryRecorder()
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { cursor, productId, limit in
            recorder.history.append((cursor, productId, limit, model.historyFetchThreadId))
            recorder.counter += 1
            return "hist-\(recorder.counter)"
        }
        model.sendMessage = { text, clientId, _, activeThreadId in
            recorder.sends.append((text, clientId, activeThreadId))
            recorder.counter += 1
            return "send-\(recorder.counter)"
        }
        return (model, recorder)
    }

    private final class HistoryRecorder {
        var history: [(cursor: String?, productId: String?, limit: UInt32, threadId: String?)] = []
        var sends: [(text: String, clientId: String, threadId: String?)] = []
        var counter = 0
    }

    private func loadTaggedChat(_ model: CoordinatorChatModel) {
        let old = message(id: "old", seq: 1, role: .operator, text: "Earlier cache question", tsMs: 100)
        let mid = message(id: "mid", seq: 2, role: .coordinator, text: "Cache work continues", tsMs: 200)
        let other = message(id: "other", seq: 3, role: .operator, text: "Unrelated flags question", tsMs: 300)
        let liveAsk = message(id: "ask", seq: 1, role: .operator, text: "How is the cache migration going?", tsMs: 1_000)
        let liveReply = message(id: "reply", seq: 2, role: .coordinator, text: "Both CAS backends are provisioned.", tsMs: 1_100)
        model.loadCrossSessionFixture(
            historyItems: [
                historical(sessionId: "gen:gen-1", item: old),
                historical(sessionId: "gen:gen-1", item: mid),
                historical(sessionId: "gen:gen-1", item: other),
            ],
            sessionDividers: [divider(sessionId: "gen:gen-1", startedAtMs: 90, generationId: "gen-1")],
            nextCursor: "100:1:gen:gen-1:old",
            liveGeneration: "gen-2",
            liveItems: [liveAsk, liveReply]
        )
        model.threads.loadFixture(
            threads: [
                thread("thr_cache", title: "Cache migration", product: "prod_a"),
                thread("thr_flags", title: "Flag cleanup", product: "prod_a"),
            ],
            selectedProductId: "prod_a",
            productSlugs: ["prod_a": "cache"]
        )
        model.threads.applyItemThreads([
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:old", threadIds: ["thr_cache"]),
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:mid", threadIds: ["thr_cache"]),
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:other", threadIds: ["thr_flags"]),
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:ask", threadIds: ["thr_cache", "thr_flags"]),
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:reply", threadIds: ["thr_cache"]),
        ])
        model.invalidateThreadFilterCaches()
    }

    // MARK: - Wire payloads

    func testFetchHistoryAndSendCarryThreadIds() {
        let client = EngineClient(socketPath: "/tmp/unused-thread-filter-wire.sock")
        client.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        XCTAssertNotNil(client.sendCoordinatorChatFetchHistory(threadId: "thr_cache", limit: 25))
        XCTAssertNotNil(client.sendCoordinatorChatSend(
            text: "continue",
            clientMessageId: "c1",
            activeThreadId: "thr_cache"
        ))

        XCTAssertEqual(sent[0]["op"] as? String, "fetch_history")
        XCTAssertEqual(sent[0]["thread_id"] as? String, "thr_cache")
        XCTAssertEqual(sent[1]["op"] as? String, "send")
        XCTAssertEqual(sent[1]["active_thread_id"] as? String, "thr_cache")
        XCTAssertNil(sent[1]["attachments"])
    }

    func testUnfilteredFetchAndSendOmitThreadFields() {
        let client = EngineClient(socketPath: "/tmp/unused-thread-filter-omit.sock")
        client.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        client.outboundRecorder = { sent.append($0) }

        XCTAssertNotNil(client.sendCoordinatorChatFetchHistory())
        XCTAssertNotNil(client.sendCoordinatorChatSend(text: "hi", clientMessageId: "c1"))
        XCTAssertNil(sent[0]["thread_id"])
        XCTAssertNil(sent[1]["active_thread_id"])
    }

    // MARK: - Filter selection

    func testSelectingAThreadFetchesFilteredHistoryAndHidesOtherLiveItems() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        XCTAssertEqual(model.timelineEntries.filter { if case .item = $0 { true } else { false } }.count, 5)

        model.selectThreadFilter("thr_cache", unfilteredFollowing: false, unfilteredAnchorEntryID: "gen:gen-1:other")
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")
        XCTAssertEqual(recorder.history.last?.threadId, "thr_cache")
        XCTAssertEqual(model.pendingScrollJump, .pinToBottom)

        let liveIds = model.timelineEntries.compactMap { entry -> String? in
            if case let .item(item) = entry, item.isLive { return item.id }
            return nil
        }
        XCTAssertEqual(liveIds, ["gen:gen-2:ask", "gen:gen-2:reply"])
        XCTAssertTrue(model.historyItems.contains(where: { $0.item.id == "other" }))

        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [
                    historical(sessionId: "gen:gen-1", item: message(id: "old", seq: 1, role: .operator, text: "Earlier cache question", tsMs: 100)),
                    historical(sessionId: "gen:gen-1", item: message(id: "mid", seq: 2, role: .coordinator, text: "Cache work continues", tsMs: 200)),
                ],
                sessionDividers: [divider(sessionId: "gen:gen-1", startedAtMs: 90, generationId: "gen-1")],
                nextCursor: nil
            )),
            requestId: recorder.history.isEmpty ? nil : "hist-\(recorder.counter)"
        )

        let itemIds = model.timelineEntries.compactMap { entry -> String? in
            if case let .item(item) = entry { return item.id }
            return nil
        }
        XCTAssertEqual(itemIds, ["gen:gen-1:old", "gen:gen-1:mid", "gen:gen-2:ask", "gen:gen-2:reply"])
        XCTAssertFalse(itemIds.contains("gen:gen-1:other"))
        XCTAssertTrue(model.historyItems.contains(where: { $0.item.id == "other" }), "unfiltered history stays loaded")
    }

    func testSameThreadClickClearsTheFilterAndRestoresTheAnchor() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache", unfilteredFollowing: false, unfilteredAnchorEntryID: "gen:gen-1:other")
        model.consumeScrollJump()
        model.selectThreadFilter("thr_cache")
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertEqual(model.pendingScrollJump, .entry(id: "gen:gen-1:other", alignTop: true))
        XCTAssertTrue(model.timelineEntries.contains { $0.id == "gen:gen-1:other" })
    }

    func testShowInFullChatClearsTheFilterAnchoredAtTheItem() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        model.consumeScrollJump()
        model.showInFullChat(itemUid: "gen:gen-2:ask")
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertEqual(model.pendingScrollJump, .entry(id: "gen:gen-2:ask"))
    }

    func testProductSwitchClearsFilterOnlyWhenTheThreadDoesNotBelong() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.threads.loadFixture(
            threads: [
                thread("thr_cache", title: "Cache migration", products: ["prod_a", "prod_b"]),
            ],
            selectedProductId: "prod_a",
            productSlugs: ["prod_a": "cache", "prod_b": "rollout"]
        )
        model.selectThreadFilter("thr_cache")
        model.setSelectedProduct(id: "prod_b")
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")

        model.setSelectedProduct(id: "prod_c")
        XCTAssertNil(model.activeFilterThreadID)
    }

    func testKillSwitchClearsTheFilterAndHidesBadges() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertFalse(model.threadBadges(forItemUid: "gen:gen-2:ask").isEmpty)

        model.apply(
            CoordinatorChatTopicEvent(
                generation: "gen-2",
                update: .threads(upserted: [], removedIds: [], itemThreads: [], threadsEnabled: false)
            )
        )
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertTrue(model.threadBadges(forItemUid: "gen:gen-2:ask").isEmpty)
    }

    // MARK: - Send tagging and MarkThreadSeen

    func testSendUnderFilterRecordsActiveThreadIdAndShowsOutgoing() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.send(text: "Keep going on the cache work"))
        XCTAssertEqual(recorder.sends.last?.threadId, "thr_cache")
        XCTAssertEqual(model.visibleOutgoing.first?.threadId, "thr_cache")
        XCTAssertEqual(model.visibleOutgoing.count, 1)
    }

    func testSelectingAReportedThreadMarksItSeenOnlyWhenVisibleContentIsSettled() {
        let (model, recorder) = connectedModel()
        var seen: [(String?, UInt64)] = []
        model.threads.markThreadSeen = { id, ts in
            seen.append((id, ts))
            return "seen-1"
        }
        model.threads.nowMs = { 9_000 }
        model.threads.loadFixture(
            threads: [thread("thr_done", title: "Done", status: .reported, reportedAt: 8_000, lastSeenAt: nil)],
            selectedProductId: "prod_a",
            productSlugs: ["prod_a": "cache"]
        )
        model.loadFixture(items: [])
        model.notePanelMounted(true)
        model.selectThreadFilter("thr_done")
        XCTAssertTrue(seen.isEmpty, "empty/loading filtered view must not mark seen")

        let reqId = "hist-\(recorder.counter)"
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-1", item: message(id: "r1", seq: 1, role: .coordinator, text: "Done", tsMs: 8_000))],
                sessionDividers: [divider(sessionId: "gen:gen-1", startedAtMs: 7_000, generationId: "gen-1")],
                nextCursor: nil
            )),
            requestId: reqId
        )
        XCTAssertEqual(seen.count, 1)
        XCTAssertEqual(seen.first?.0, "thr_done")
        XCTAssertFalse(model.threads.thread(id: "thr_done")?.hasUnreadReport ?? true)
    }

    func testThreadsPushFlippingToReportedWhileViewingMarksSeen() {
        let (model, recorder) = connectedModel()
        var seen: [(String?, UInt64)] = []
        model.threads.markThreadSeen = { id, ts in
            seen.append((id, ts))
            return "seen-push"
        }
        model.threads.nowMs = { 12_000 }
        loadTaggedChat(model)
        model.notePanelMounted(true)
        model.selectThreadFilter("thr_cache")
        model.apply(
            .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
            requestId: "hist-\(recorder.counter)"
        )
        model.noteViewportFollowing(true)

        let reported = thread("thr_cache", title: "Cache migration", status: .reported, reportedAt: 11_000, lastSeenAt: nil)
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .threads(upserted: [reported], removedIds: [], itemThreads: [], threadsEnabled: true)
        ))
        XCTAssertEqual(seen.map(\.0), ["thr_cache"])
    }

    // MARK: - Explicit jump while paused

    func testExplicitJumpExecutesWhileFollowingIsPaused() {
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        XCTAssertFalse(follow.isFollowing)

        var order: [String] = []
        let expectation = expectation(description: "explicit jump applied")
        follow.scheduleExplicitJump(
            scroll: { order.append("scroll") },
            onApplied: {
                order.append("consumed")
                expectation.fulfill()
            }
        )
        wait(for: [expectation], timeout: 1.0)
        XCTAssertFalse(follow.isFollowing)
        XCTAssertEqual(order, ["scroll", "consumed"])
    }

    func testConsumedJumpWaitsForRequestedRowMeasurementAndTracksLaterReflow() throws {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 283, height: 491))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 283, height: 5088))
        scroll.documentView = document
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        defer { observer.attach(nil) }
        observer.notePendingEntryJump(.entry(id: "requested", alignTop: true))
        // Reproduce the estimated landing from the CI failure. The requested
        // row deliberately has no measured frame until after consumption settles.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 2447))
        follow.noteRowFrame("estimated-landing", frame: CGRect(x: 0, y: 2430, width: 283, height: 67))
        observer.notePendingEntryJump(nil)
        let settled = expectation(description: "settle work dequeued")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.16) { settled.fulfill() }
        wait(for: [settled], timeout: 2)
        follow.noteRowFrame("requested", frame: CGRect(x: 0, y: 2623.5, width: 283, height: 67))
        follow.prepareNativeDrawing?()
        XCTAssertEqual(scroll.contentView.bounds.minY, 2623.5, accuracy: 0.5)
        XCTAssertEqual(try XCTUnwrap(follow.savedReadingAnchor).rowID, "requested")
        XCTAssertEqual(try XCTUnwrap(follow.savedReadingAnchor).offsetFromRowTop, 0, accuracy: 0.5)

        // A later measurement above the row must preserve the requested top,
        // even after the old fixed settle window has ended.
        follow.noteRowFrame("requested", frame: CGRect(x: 0, y: 2800, width: 283, height: 67))
        follow.prepareNativeDrawing?()
        XCTAssertEqual(scroll.contentView.bounds.minY, 2800, accuracy: 0.5)
    }

    private func waitForExplicitSettle() {
        let settled = expectation(description: "explicit settle dequeued")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.16) { settled.fulfill() }
        wait(for: [settled], timeout: 2)
    }

    func testConsumedUnmeasuredJumpRequestsRealization() {
        final class Document: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
        scroll.documentView = Document(frame: NSRect(x: 0, y: 0, width: 300, height: 4000))
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        defer { observer.attach(nil) }
        let realized = expectation(description: "target requested")
        follow.positionReadingAnchorRow = { id, anchor, _ in
            XCTAssertEqual(id, "target")
            XCTAssertEqual(anchor, .top)
            follow.noteRowFrame(id, frame: CGRect(x: 0, y: 1800, width: 300, height: 100))
            realized.fulfill()
        }
        observer.notePendingEntryJump(.entry(id: "target", alignTop: true))
        observer.notePendingEntryJump(nil)
        wait(for: [realized], timeout: 2)
        XCTAssertEqual(scroll.contentView.bounds.minY, 1800, accuracy: 0.5)
    }

    func testNativeLiveScrollCancelsPendingRestore() {
        final class Document: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
        scroll.documentView = Document(frame: NSRect(x: 0, y: 0, width: 300, height: 4000))
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        defer { observer.attach(nil) }
        observer.notePendingEntryJump(.entry(id: "target", alignTop: true))
        observer.notePendingEntryJump(nil)
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
        waitForExplicitSettle()
        follow.noteRowFrame("target", frame: CGRect(x: 0, y: 1800, width: 300, height: 100))
        follow.prepareNativeDrawing?()
        XCTAssertEqual(scroll.contentView.bounds.minY, 900, accuracy: 0.5)
    }

    func testAbandonedSeekResumesReadingAnchorCompensation() {
        final class Document: NSView { override var isFlipped: Bool { true } }
        for failed in [false, true] {
            let (model, recorder) = connectedModel()
            loadHistoryWithCursor(model)
            let follow = model.followState
            follow.pauseFollowing()
            let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
            scroll.documentView = Document(frame: NSRect(x: 0, y: 0, width: 300, height: 4000))
            let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
            observer.attach(scroll)
            defer { observer.attach(nil) }
            model.showInFullChat(itemUid: "gen:gen-0:missing")
            observer.notePendingEntryJump(model.pendingScrollJump)
            scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
            follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 900, width: 300, height: 200))
            if failed {
                XCTAssertTrue(model.handleRequestError("boom", requestId: "hist-\(recorder.counter)"))
            } else {
                model.apply(.history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
                            requestId: "hist-\(recorder.counter)")
            }
            observer.notePendingEntryJump(model.pendingScrollJump)
            XCTAssertNil(model.pendingScrollJump)
            follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 1100, width: 300, height: 200))
            follow.prepareNativeDrawing?()
            XCTAssertEqual(scroll.contentView.bounds.minY, 1100, accuracy: 0.5)
        }
    }

    // MARK: - Optimistic tagging isolation

    func testQueuedAndFailedFilteredSendsDoNotLeakOffFilterItemsOrPermissions() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.send(text: "Cache question"))
        let clientId = model.outgoing.first!.clientMessageId
        model.apply(.sent(clientMessageId: clientId), requestId: "send-2")
        XCTAssertEqual(model.outgoing.first?.status, .queued)

        let versionBefore = model.scrollVersion
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(message(id: "unrelated-live", seq: 20, role: .coordinator, text: "Other thread reply"))
        ))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(permissionItem(id: "perm-off", seq: 21))
        ))

        XCTAssertEqual(model.scrollVersion, versionBefore)
        XCTAssertFalse(model.itemPassesFilter("gen:gen-2:unrelated-live"))
        XCTAssertEqual(model.offFilterPendingPermissionEntryID, "gen:gen-2:perm-off")
    }

    func testOptimisticEchoIsKeyedByOriginatingThreadAndRetiredByAuthoritativeTags() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.send(text: "Hello cache"))
        let clientId = model.outgoing.first!.clientMessageId

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(message(id: "echo-1", seq: 15, role: .operator, text: "Hello cache", clientMessageId: clientId))
        ))
        XCTAssertTrue(model.itemPassesFilter("gen:gen-2:echo-1"))

        model.selectThreadFilter("thr_flags")
        XCTAssertFalse(model.itemPassesFilter("gen:gen-2:echo-1"), "optimistic tag must not leak to another thread")

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .threads(
                upserted: [],
                removedIds: [],
                itemThreads: [CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:echo-1", threadIds: ["thr_cache"])],
                threadsEnabled: true
            )
        ))
        XCTAssertTrue(model.optimisticFilterItemUidsByThread.isEmpty)
    }

    // MARK: - Retired threads

    func testMergingAwayTheFilteredThreadFollowsTheSurvivor() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.send(text: "Hello cache"))
        let clientId = model.outgoing.first!.clientMessageId
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(message(id: "echo-1", seq: 15, role: .operator, text: "Hello cache", clientMessageId: clientId))
        ))
        XCTAssertTrue(model.send(text: "Still unsent"))

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .threads(
                upserted: [],
                removedIds: ["thr_cache"],
                mergedIds: ["thr_cache": "thr_flags"],
                itemThreads: [],
                threadsEnabled: true
            )
        ))

        XCTAssertEqual(model.activeFilterThreadID, "thr_flags")
        XCTAssertEqual(model.activeThreadFilter?.id, "thr_flags")
        XCTAssertEqual(recorder.history.last?.threadId, "thr_flags")
        XCTAssertTrue(model.itemPassesFilter("gen:gen-2:echo-1"))
        XCTAssertNil(model.optimisticFilterItemUidsByThread["thr_cache"])
        XCTAssertEqual(model.outgoing.map(\.threadId), ["thr_flags"])
    }

    func testRemovingTheFilteredThreadWithoutASurvivorClearsTheFilter() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .threads(upserted: [], removedIds: ["thr_cache"], itemThreads: [], threadsEnabled: true)
        ))

        XCTAssertNil(model.activeFilterThreadID)
    }

    // MARK: - Viewport anchor snapshot

    func testCaptureScrollSnapshotUsesVisibleDurableEntry() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        follow.visibleAnchorResolver = { model.firstVisibleDurableEntryID(in: $0) }
        follow.noteRowVisibility("gen:gen-2:ask", isVisible: true)
        follow.noteRowVisibility("gen:gen-1:mid", isVisible: true)

        let snapshot = follow.captureScrollSnapshot()
        XCTAssertFalse(snapshot.wasFollowing)
        XCTAssertEqual(snapshot.anchorEntryID, "gen:gen-1:mid")
    }

    /// Drives the hosted transcript: real row visibility has to produce the
    /// anchor, and clearing the filter has to put that row back at the top.
    func testClearingAFilterRestoresTheRowTheReaderScrolledTo() throws {
        try checkFilterRestore()
    }

    func testFilterRestoreWithRowReflowBeforeClear() throws {
        try checkFilterRestore(reflowPhase: .beforeClear)
    }

    func testFilterRestoreWithRowReflowDuringClear() throws {
        try checkFilterRestore(reflowPhase: .duringClear)
    }

    func testFilterRestoreWithRowReflowAfterJumpConsumption() throws {
        try checkFilterRestore(reflowPhase: .afterConsumption)
    }

    func testFilterRestoreWithRowReflowAfterJumpSettleWindow() throws {
        try checkFilterRestore(reflowPhase: .afterSettleWindow)
    }

    private enum ReflowPhase: String {
        case beforeClear, duringClear, afterConsumption, afterSettleWindow
    }

    private func checkFilterRestore(reflowPhase: ReflowPhase? = nil) throws {
        let (model, _) = connectedModel()
        loadLongTaggedChat(model)
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        // The threads pane has its own scroll view; the transcript is the tall one.
        let scroll = try XCTUnwrap(scrollViews(in: host).max {
            ($0.documentView?.frame.height ?? 0) < ($1.documentView?.frame.height ?? 0)
        })
        let tail = scroll.documentVisibleRect.minY
        XCTAssertGreaterThan(tail, 1000)
        for _ in 0..<8 {
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 200)
            settle(host)
        }
        XCTAssertLessThan(scroll.documentVisibleRect.minY, tail - 500)
        let anchor = try XCTUnwrap(topRow(probe, in: scroll))
        let savedRowFrames = probe.rowFrames
        let savedAnchorFrame = probe.rowFrames[anchor]
        let savedDocHeight = scroll.documentView?.frame.height ?? -1
        let savedOffsetY = scroll.documentVisibleRect.minY

        try AccessibilityTestHelpers.withAccessibilityTree {
            let badge = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-thread-badge-thr_cache", in: host))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(badge))
        }
        settle(host)
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")
        let filteredDocHeight = scroll.documentView?.frame.height ?? -1
        let snapshotAnchor = model.unfilteredScrollSnapshot?.anchorEntryID
        let scrollCommandsBeforeClear = probe.scrollCommands

        // Narrowing the real transcript forces wrapping/measurement changes
        // above the reader's row without injecting synthetic probe geometry.
        let reflow = { window.setContentSize(NSSize(width: 300, height: 620)) }
        if reflowPhase == .beforeClear {
            reflow()
            settle(host)
        }
        model.clearThreadFilter()
        if let reflowPhase, reflowPhase != .beforeClear {
            if reflowPhase != .duringClear {
                // Schedule the stimulus from consumption, rather than assuming
                // SwiftUI will consume the jump on a particular layout pass.
                for _ in 0..<20 {
                    if model.pendingScrollJump == nil { break }
                    RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                    host.layoutSubtreeIfNeeded()
                }
                XCTAssertNil(model.pendingScrollJump, "reflow must happen after jump consumption")
                if reflowPhase == .afterSettleWindow {
                    // The app starts its 0.12s window when consumption is observed.
                    let settled = expectation(description: "settle work dequeued")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.16) { settled.fulfill() }
        wait(for: [settled], timeout: 2)
                    host.layoutSubtreeIfNeeded()
                }
            }
            reflow()
        }
        var restoreSamples: [String] = []
        let restoreStarted = Date()
        for _ in 0..<20 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
            restoreSamples.append("t=\(Date().timeIntervalSince(restoreStarted)) "
                + "visible=\(scroll.documentVisibleRect) height=\(scroll.documentView?.frame.height ?? -1) "
                + "anchor=\(Self.formatRect(probe.rowFrames[anchor])) "
                + "pending=\(model.pendingScrollJump != nil)")
        }
        let waitReason = "fixed(passes=20,tickMs=20,reflow=\(reflowPhase?.rawValue ?? "none"))"
        let checkedDocHeight = scroll.documentView?.frame.height ?? -1
        let checkedOffsetY = scroll.documentVisibleRect.minY
        let restorePending = model.pendingScrollJump != nil
        let restoredFrame = probe.rowFrames[anchor]
        let scrollCommandsAfterClear = probe.scrollCommands

        let emitDiag: (CGFloat?, String) -> Void = { expectedOffset, failureKind in
            let expected = expectedOffset.map { String(format: "%.2f", $0) } ?? "nil"
            let delta = expectedOffset.map { String(format: "%.2f", checkedOffsetY - $0) } ?? "nil"
            fputs(
                "CHAT_FILTER_RESTORE_DIAG kind=\(failureKind) anchor=\(anchor) "
                    + "snapshotAnchor=\(snapshotAnchor ?? "nil") "
                    + "expectedOffset=\(expected) actualOffset=\(String(format: "%.2f", checkedOffsetY)) "
                    + "delta=\(delta) savedOffset=\(String(format: "%.2f", savedOffsetY)) "
                    + "savedFrame=\(Self.formatRect(savedAnchorFrame)) "
                    + "checkedFrame=\(Self.formatRect(restoredFrame)) "
                    + "savedDocH=\(String(format: "%.2f", savedDocHeight)) "
                    + "filteredDocH=\(String(format: "%.2f", filteredDocHeight)) "
                    + "checkedDocH=\(String(format: "%.2f", checkedDocHeight)) "
                    + "restorePending=\(restorePending) "
                    + "cmds=\(scrollCommandsBeforeClear)->\(scrollCommandsAfterClear) "
                    + "following=\(model.followState.isFollowing) "
                    + "pendingTail=\(model.followState.pendingTailRealizationID ?? "nil") "
                    + "wait=\(waitReason) samples=[\(restoreSamples.joined(separator: "; "))]\n", stderr
            )
        }

        if restorePending {
            emitDiag(restoredFrame?.minY, "pending-jump")
        }
        XCTAssertNil(model.pendingScrollJump)
        guard let restored = restoredFrame else {
            emitDiag(nil, "anchor-unmounted")
            XCTFail("\(anchor) is not mounted after clearing")
            return
        }
        if abs(restored.minY - checkedOffsetY) > 4 {
            emitDiag(restored.minY, "offset-mismatch")
        }
        XCTAssertEqual(restored.minY, checkedOffsetY, accuracy: 4)
        if let reflowPhase {
            let changedAboveAnchor = savedRowFrames.contains { id, frame in
                guard frame.minY < (savedAnchorFrame?.minY ?? 0),
                      let current = probe.rowFrames[id] else { return false }
                return abs(current.height - frame.height) > 4
            }
            XCTAssertTrue(changedAboveAnchor, "attempt must change a measured row height above the anchor")
            print("CHAT_FILTER_REFLOW_ATTEMPT phase=\(reflowPhase.rawValue) changedAboveAnchor=\(changedAboveAnchor) "
                + "offset=\(checkedOffsetY) anchorY=\(restored.minY)")
        }
    }

    private static func formatRect(_ rect: CGRect?) -> String {
        guard let rect else { return "nil" }
        return String(format: "(%.2f,%.2f,%.2f,%.2f)", rect.minX, rect.minY, rect.width, rect.height)
    }

    private func loadLongTaggedChat(_ model: CoordinatorChatModel) {
        let items = (1...80).map { index in
            message(id: "m\(index)", seq: UInt64(index), role: index.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Cache migration update number \(index).", tsMs: UInt64(index * 100))
        }
        model.loadCrossSessionFixture(
            historyItems: items.map { historical(sessionId: "gen:gen-1", item: $0) },
            sessionDividers: [divider(sessionId: "gen:gen-1", startedAtMs: 90, generationId: "gen-1")],
            liveGeneration: "gen-2",
            liveItems: []
        )
        model.threads.loadFixture(
            threads: [thread("thr_cache", title: "Cache migration", product: "prod_a")],
            selectedProductId: "prod_a",
            productSlugs: ["prod_a": "cache"]
        )
        model.threads.applyItemThreads(stride(from: 4, through: 80, by: 4).map {
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:m\($0)", threadIds: ["thr_cache"])
        })
        model.invalidateThreadFilterCaches()
    }

    private func scrollViews(in view: NSView) -> [NSScrollView] {
        ((view as? NSScrollView).map { [$0] } ?? []) + view.subviews.flatMap { scrollViews(in: $0) }
    }

    /// The first transcript item (by sequence) that intersects the viewport.
    private func topRow(_ probe: CoordinatorChatRenderProbe, in scroll: NSScrollView) -> String? {
        let visible = scroll.documentVisibleRect
        return probe.rowFrames
            .filter { $0.key.hasPrefix("gen:gen-1:m") && $0.value.intersects(visible) }
            .min { $0.value.minY < $1.value.minY }?
            .key
    }

    private func settle(_ host: NSView) {
        for _ in 0..<20 {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
    }

    // MARK: - Show in full chat seeks historical target

    func testShowInFullChatSeeksTargetLoadedOnlyInFilteredHistory() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        let targetItem = message(id: "deep-old", seq: 1, role: .coordinator, text: "Deep archive", tsMs: 50)
        let filteredReq = "hist-\(recorder.counter)"
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-0", item: targetItem)],
                sessionDividers: [divider(sessionId: "gen:gen-0", startedAtMs: 40, generationId: "gen-0")],
                nextCursor: nil
            )),
            requestId: filteredReq
        )

        let beforeCount = recorder.history.count
        model.showInFullChat(itemUid: "gen:gen-0:deep-old")
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertEqual(model.pendingScrollJump, .entry(id: "gen:gen-0:deep-old"))
        XCTAssertEqual(recorder.history.count, beforeCount + 1)
        XCTAssertNil(recorder.history.last?.threadId)
        XCTAssertEqual(model.seekingFullChatEntryID, "gen:gen-0:deep-old")

        let seekReq = "hist-\(recorder.counter)"
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-0", item: targetItem)],
                sessionDividers: [divider(sessionId: "gen:gen-0", startedAtMs: 40, generationId: "gen-0")],
                nextCursor: nil
            )),
            requestId: seekReq
        )
        XCTAssertNil(model.seekingFullChatEntryID)
        XCTAssertTrue(model.canJumpToTimelineEntry("gen:gen-0:deep-old"))
    }

    // MARK: - Clear resets shared fetch state

    func testClearThreadFilterResetsSharedHistoryFetchState() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        model.emptyHistoryPageHops = 3
        model.clearThreadFilter()
        XCTAssertFalse(model.isLoadingOlderHistory)
        XCTAssertNil(model.historyLoadError)
        XCTAssertEqual(model.emptyHistoryPageHops, 0)
    }

    // MARK: - Rollover preserves filtered history items

    func testGenerationRolloverArchivesMatchingLiveItemsIntoFilteredHistory() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.filteredHistoryItems.isEmpty)

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-3",
            update: .item(message(id: "new-gen", seq: 1, role: .coordinator, text: "New generation"))
        ))
        let archivedIds = Set(model.filteredHistoryItems.map(\.itemUid))
        XCTAssertTrue(archivedIds.contains("gen:gen-2:ask"))
        XCTAssertTrue(archivedIds.contains("gen:gen-2:reply"))
    }

    // MARK: - Send captures thread at submission time

    func testRetrySendUsesCapturedThreadIdEvenAfterFilterChanges() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertTrue(model.send(text: "Pinned to cache"))
        let clientId = model.outgoing.first!.clientMessageId
        model.apply(.backendNotRunning(reason: "boom"), requestId: "send-\(recorder.counter)")

        model.selectThreadFilter("thr_flags")
        model.retrySend(clientMessageId: clientId)
        XCTAssertEqual(recorder.sends.last?.threadId, "thr_cache")
    }

    func testRetryOfUnfilteredSendKeepsNilThreadIdWhenFilterIsActive() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        XCTAssertTrue(model.send(text: "Unfiltered message"))
        let clientId = model.outgoing.first!.clientMessageId
        model.apply(.backendNotRunning(reason: "boom"), requestId: "send-\(recorder.counter)")

        model.selectThreadFilter("thr_cache")
        model.retrySend(clientMessageId: clientId)
        XCTAssertNil(recorder.sends.last?.threadId)
    }

    // MARK: - No dangling live divider when filter has no live content

    func testFilteredTimelineOmitsLiveDividerWithoutFilteredLiveContent() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.threads.applyItemThreads([
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:ask", threadIds: ["thr_flags"]),
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:reply", threadIds: ["thr_flags"]),
        ])
        model.invalidateThreadFilterCaches()
        model.selectThreadFilter("thr_cache")
        let reqId = "hist-\(recorder.counter)"
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-1", item: message(id: "old", seq: 1, role: .operator, text: "Earlier cache question", tsMs: 100))],
                sessionDividers: [divider(sessionId: "gen:gen-1", startedAtMs: 90, generationId: "gen-1")],
                nextCursor: nil
            )),
            requestId: reqId
        )

        let hasLiveDivider = model.timelineEntries.contains { entry in
            if case let .sessionDivider(div) = entry { return div.sessionId == "gen:gen-2" }
            return false
        }
        XCTAssertFalse(hasLiveDivider)
    }

    // MARK: - Scroll isolation and permission banner

    func testOffFilterLiveItemsDoNotBumpScrollVersion() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        let version = model.scrollVersion
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(message(id: "noise", seq: 8, role: .operator, text: "Unrelated", tsMs: 2_000))
        ))
        XCTAssertEqual(model.scrollVersion, version)
        XCTAssertFalse(model.timelineEntries.contains { $0.id == "gen:gen-2:noise" })

        model.threads.applyItemThreads([
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-2:cache-follow", threadIds: ["thr_cache"]),
        ])
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(message(id: "cache-follow", seq: 9, role: .operator, text: "And the CAS cutover?", tsMs: 2_100))
        ))
        XCTAssertGreaterThan(model.scrollVersion, version)
        XCTAssertTrue(model.timelineEntries.contains { $0.id == "gen:gen-2:cache-follow" })
    }

    func testOffFilterPendingPermissionSurfacesAJumpBanner() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .item(permissionItem())
        ))
        model.selectThreadFilter("thr_cache")
        XCTAssertEqual(model.offFilterPendingPermissionEntryID, "gen:gen-2:perm-1")

        model.showOffFilterPermission()
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertEqual(model.pendingScrollJump, .entry(id: "gen:gen-2:perm-1"))
    }

    // MARK: - Unsatisfiable jumps are consumed

    func testSeekThatExhaustsTheCursorConsumesTheJump() {
        let (model, recorder) = connectedModel()
        loadHistoryWithCursor(model)
        model.selectThreadFilter("thr_cache")
        model.showInFullChat(itemUid: "gen:gen-0:missing")
        XCTAssertEqual(recorder.history.last?.cursor, "older-1")

        model.apply(
            .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
            requestId: "hist-\(recorder.counter)"
        )
        XCTAssertNil(model.seekingFullChatEntryID)
        XCTAssertNil(model.pendingScrollJump)
    }

    func testSeekThatFailsToFetchConsumesTheJump() {
        let (model, recorder) = connectedModel()
        loadHistoryWithCursor(model)
        model.showInFullChat(itemUid: "gen:gen-0:missing")
        XCTAssertTrue(model.handleRequestError("boom", requestId: "hist-\(recorder.counter)"))
        XCTAssertNil(model.seekingFullChatEntryID)
        XCTAssertNil(model.pendingScrollJump)
    }

    func testSeekThatCannotSendConsumesTheJump() {
        let (model, _) = connectedModel()
        loadHistoryWithCursor(model)
        model.fetchHistory = { _, _, _ in nil }
        model.showInFullChat(itemUid: "gen:gen-0:missing")
        XCTAssertNil(model.seekingFullChatEntryID)
        XCTAssertNil(model.pendingScrollJump)
    }

    func testRevealConversationSeeksUnloadedGenerationAndClearsUnrelatedFilter() {
        let (model, recorder) = connectedModel()
        loadHistoryWithCursor(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")

        model.revealConversation(target: #"{"session_id":"sess-0","generation_id":"gen-0"}"#)
        XCTAssertNil(model.activeFilterThreadID)
        XCTAssertEqual(model.seekingFullChatEntryID, "session-divider:gen:gen-0")
        XCTAssertEqual(model.pendingScrollJump, .entry(id: "session-divider:gen:gen-0"))
        XCTAssertEqual(recorder.history.last?.cursor, "older-1")
    }

    func testRevealConversationKeepsAlreadySelectedThreadOpen() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")

        model.revealConversation(target: #"{"thread_id":"thr_cache"}"#)
        XCTAssertEqual(model.activeFilterThreadID, "thr_cache")
    }

    // MARK: - Rollover while filtered

    func testClearingTheFilterRefreshesUnfilteredHistoryAfterARollover() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        model.apply(
            .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
            requestId: "hist-\(recorder.counter)"
        )
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-4",
            update: .item(message(id: "new-gen", seq: 1, role: .coordinator, text: "New generation"))
        ))
        XCTAssertEqual(recorder.history.last?.threadId, "thr_cache")

        model.clearThreadFilter()
        XCTAssertNil(recorder.history.last?.threadId)
        XCTAssertNil(recorder.history.last?.cursor)

        // Rows archived at rollover do not prove the gap is closed.
        let archived = message(id: "reply", seq: 2, role: .coordinator, text: "Archived", tsMs: 1_100)
        let missed = message(id: "missed", seq: 1, role: .coordinator, text: "Missed", tsMs: 2_000)
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-3", item: missed)],
                sessionDividers: [],
                nextCursor: "gap-1"
            )),
            requestId: "hist-\(recorder.counter)"
        )
        XCTAssertEqual(recorder.history.last?.cursor, "gap-1")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-2", item: archived)],
                sessionDividers: [],
                nextCursor: "gap-2"
            )),
            requestId: "hist-\(recorder.counter)"
        )
        XCTAssertEqual(recorder.history.last?.cursor, "gap-2")
        let known = model.historyItems.first { $0.sessionId == "gen:gen-1" }!
        model.apply(
            .history(CoordinatorChatHistoryPage(items: [known], sessionDividers: [], nextCursor: "gap-3")),
            requestId: "hist-\(recorder.counter)"
        )
        XCTAssertTrue(model.timelineEntries.contains { $0.id == "gen:gen-3:missed" })
        XCTAssertFalse(model.unfilteredHistory.isStale)
        XCTAssertFalse(recorder.history.contains { $0.cursor == "gap-3" })
    }

    func testSelectingAFilterDuringARefreshRefreshesUnfilteredHistoryOnClear() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-3",
            update: .item(message(id: "new-gen", seq: 1, role: .coordinator, text: "New generation"))
        ))
        XCTAssertNil(recorder.history.last?.threadId)

        model.selectThreadFilter("thr_cache")
        model.clearThreadFilter()

        XCTAssertNil(recorder.history.last?.threadId)
        XCTAssertNil(recorder.history.last?.cursor)
        XCTAssertTrue(model.unfilteredHistory.isStale)
    }

    private func loadHistoryWithCursor(_ model: CoordinatorChatModel) {
        loadTaggedChat(model)
        model.loadCrossSessionFixture(
            historyItems: model.historyItems,
            sessionDividers: [],
            nextCursor: "older-1",
            liveGeneration: "gen-2",
            liveItems: model.items
        )
    }

    func testMismatchedFilteredHistoryPageIsDropped() {
        let (model, recorder) = connectedModel()
        loadTaggedChat(model)
        model.selectThreadFilter("thr_cache")
        let firstRequest = "hist-\(recorder.counter)"
        model.selectThreadFilter("thr_flags")
        model.apply(
            .history(CoordinatorChatHistoryPage(
                items: [historical(sessionId: "gen:gen-1", item: message(id: "old", seq: 1, role: .operator, text: "stale", tsMs: 100))],
                sessionDividers: [],
                nextCursor: nil
            )),
            requestId: firstRequest
        )
        XCTAssertTrue(model.filteredHistoryItems.isEmpty)
        XCTAssertEqual(model.activeFilterThreadID, "thr_flags")
    }

    func testBadgesIncludeEveryTaggedThreadAndMarkTheSelection() {
        let (model, _) = connectedModel()
        loadTaggedChat(model)
        let badges = model.threadBadges(forItemUid: "gen:gen-2:ask")
        XCTAssertEqual(badges.map(\.id), ["thr_cache", "thr_flags"])
        XCTAssertTrue(badges.allSatisfy { !$0.isSelected })

        model.selectThreadFilter("thr_cache")
        let selected = model.threadBadges(forItemUid: "gen:gen-2:ask")
        XCTAssertEqual(selected.first { $0.id == "thr_cache" }?.isSelected, true)
        XCTAssertEqual(selected.first { $0.id == "thr_flags" }?.isSelected, false)
    }
}
