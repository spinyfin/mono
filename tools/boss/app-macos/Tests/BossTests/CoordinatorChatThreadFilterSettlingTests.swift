import SwiftUI
import XCTest

@testable import Boss

/// What a filtered transcript does before the engine has caught up: live rows
/// awaiting tags, a pending first history page, and a panel nobody can see.
@MainActor
final class CoordinatorChatThreadFilterSettlingTests: XCTestCase {
    // MARK: - Optimistic turn overlay

    func testStreamedReplyStaysVisibleWhenItFinalizesWithoutTags() throws {
        let (model, sent) = filteredModel()
        model.send(text: "Ship it?")
        let clientId = try XCTUnwrap(sent.clientId)
        model.apply(itemEvent(message("echo", seq: 1, role: .operator, clientMessageId: clientId)))
        model.apply(deltaEvent(itemId: "answer", seq: 2))
        XCTAssertEqual(model.visibleStreamingDisplay?.itemId, "answer")

        model.apply(itemEvent(toolCall("tool", seq: 3)))
        model.apply(itemEvent(message("answer", seq: 4, role: .coordinator)))

        XCTAssertNil(model.visibleStreamingDisplay)
        XCTAssertEqual(liveEntryIDs(model), ["gen:gen-1:echo", "gen:gen-1:tool", "gen:gen-1:answer"])
    }

    func testAuthoritativeTagsOverrideTheTurnOverlayAndSurviveUpdates() throws {
        let (model, sent) = filteredModel()
        model.send(text: "Ship it?")
        let clientId = try XCTUnwrap(sent.clientId)
        model.apply(itemEvent(message("echo", seq: 1, role: .operator, clientMessageId: clientId)))
        model.apply(itemEvent(toolCall("tool", seq: 2)))
        model.threads.applyItemThreads([
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:tool", threadIds: ["thr_other"]),
        ])
        model.retireOptimisticFilterTags(for: [
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:tool", threadIds: ["thr_other"]),
        ])
        model.apply(itemEvent(toolCall("tool", seq: 2, updatedSeq: 3)))

        XCTAssertEqual(liveEntryIDs(model), ["gen:gen-1:echo"])
    }

    func testTurnOverlayEndsAtTheTurnBoundaryAndSkipsPermissions() throws {
        let (model, sent) = filteredModel()
        model.send(text: "Ship it?")
        let clientId = try XCTUnwrap(sent.clientId)
        model.apply(itemEvent(message("echo", seq: 1, role: .operator, clientMessageId: clientId)))
        model.apply(itemEvent(permission("perm", seq: 2)))
        model.apply(itemEvent(CoordinatorChatItem(
            id: "end", seq: 3, updatedSeq: 3, tsMs: 3_000,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: false, error: nil, origin: nil, stopReason: nil
            ))
        )))
        model.apply(itemEvent(message("later", seq: 4, role: .coordinator)))

        XCTAssertEqual(liveEntryIDs(model), ["gen:gen-1:echo"])
        XCTAssertEqual(model.offFilterPendingPermissionEntryID, "gen:gen-1:perm")
    }

    func testReplyDeliveredByASnapshotStaysVisible() throws {
        let (model, sent) = filteredModel()
        model.send(text: "Ship it?")
        let clientId = try XCTUnwrap(sent.clientId)

        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [
                    message("echo", seq: 1, role: .operator, clientMessageId: clientId),
                    message("answer", seq: 2, role: .coordinator),
                ],
                lastSeq: 2,
                state: connectionState,
                inProgress: nil
            )),
            requestId: nil
        )

        XCTAssertEqual(liveEntryIDs(model), ["gen:gen-1:echo", "gen:gen-1:answer"])
    }

    // MARK: - Seen reports

    func testReportIsNotMarkedSeenUntilThePanelCanBeSeen() {
        let (model, _) = filteredModel()
        let seen = recordSeen(model)
        completeInitialPage(model)
        applyTaggedLiveRow(model)
        model.notePanelMounted(false)

        report(model)
        XCTAssertEqual(seen.ids, [], "collapsed panel")

        model.notePanelSurfaceVisible(false)
        model.notePanelMounted(true)
        XCTAssertEqual(seen.ids, [], "panel behind another view")

        model.notePanelSurfaceVisible(true)
        XCTAssertEqual(seen.ids, ["thr_a"])
    }

    func testReportIsNotMarkedSeenWhileTheInitialFilteredFetchIsPending() {
        let (model, _) = filteredModel()
        let seen = recordSeen(model)
        model.notePanelMounted(true)
        applyTaggedLiveRow(model)
        XCTAssertFalse(model.timelineEntries.isEmpty)

        report(model)
        XCTAssertEqual(seen.ids, [])

        completeInitialPage(model)
        XCTAssertEqual(seen.ids, ["thr_a"])
    }

    func testRemovingTheHostedPanelMarksItUnmounted() {
        let model = CoordinatorChatModel()
        let host = NSHostingView(rootView: AnyView(HostedCoordinatorChatPanel(model: model)))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 500),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }

        settle(host) { model.isPanelMounted }
        XCTAssertTrue(model.isPanelMounted)

        host.rootView = AnyView(EmptyView())
        settle(host) { !model.isPanelMounted }
        XCTAssertFalse(model.isPanelMounted)
    }

    // MARK: - Placeholder

    func testFilteredViewSaysWhetherItIsLoadingOrEmpty() {
        let (model, _) = filteredModel()
        XCTAssertEqual(model.filteredHistoryPlaceholder, .loading)

        completeInitialPage(model)
        XCTAssertEqual(model.filteredHistoryPlaceholder, .empty)

        model.clearThreadFilter()
        XCTAssertNil(model.filteredHistoryPlaceholder)
    }

    // MARK: - Fixtures

    private final class Sent {
        var clientId: String?
    }

    private final class Seen {
        var ids: [String?] = []
    }

    private let connectionState = CoordinatorChatConnectionState(
        authState: .authenticated, cancelRequested: false, lastSeq: 0, phase: .idle,
        supportsAsyncTasks: true, supportsBackgroundSubagents: true,
        agentName: "claude-agent-acp", agentVersion: "0.110.0",
        mode: "auto", model: "claude-opus-4-6", sessionId: "fixture-session", usage: nil
    )

    /// Live generation `gen-1`, filtered to `thr_a`, first history page pending.
    private func filteredModel() -> (CoordinatorChatModel, Sent) {
        let model = CoordinatorChatModel()
        let sent = Sent()
        model.fetch = { _ in "fetch-1" }
        model.fetchHistory = { _, _, _ in "hist-1" }
        model.sendMessage = { _, clientId, _, _ in
            sent.clientId = clientId
            return "send-1"
        }
        model.loadCrossSessionFixture(
            historyItems: [], sessionDividers: [], nextCursor: nil,
            liveGeneration: "gen-1", liveItems: [], state: connectionState
        )
        model.threads.loadFixture(
            threads: [summary(status: .active, reportedAt: nil)],
            selectedProductId: "prod_a",
            productSlugs: ["prod_a": "cache"]
        )
        model.selectThreadFilter("thr_a")
        return (model, sent)
    }

    private func summary(status: CoordinatorThreadStatus, reportedAt: UInt64?) -> CoordinatorThreadSummary {
        CoordinatorThreadSummary(
            id: "thr_a", primaryProductId: "prod_a", title: "Cache", status: status,
            lastActivityAtMs: 100, reportedAtMs: reportedAt, lastSeenAtMs: nil, productIds: ["prod_a"]
        )
    }

    private func applyTaggedLiveRow(_ model: CoordinatorChatModel) {
        model.apply(itemEvent(message("live", seq: 1, role: .coordinator)))
        model.threads.applyItemThreads([
            CoordinatorChatItemThreadTags(itemUid: "gen:gen-1:live", threadIds: ["thr_a"]),
        ])
        model.invalidateThreadFilterCaches()
    }

    private func recordSeen(_ model: CoordinatorChatModel) -> Seen {
        let seen = Seen()
        model.threads.markThreadSeen = { id, _ in
            seen.ids.append(id)
            return "seen-1"
        }
        return seen
    }

    private func report(_ model: CoordinatorChatModel) {
        model.apply(CoordinatorChatTopicEvent(
            generation: "",
            update: .threads(
                upserted: [summary(status: .reported, reportedAt: 8_000)],
                removedIds: [], itemThreads: [], threadsEnabled: true
            )
        ))
    }

    private func completeInitialPage(_ model: CoordinatorChatModel) {
        model.notePanelMounted(true)
        model.apply(
            .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
            requestId: "hist-1"
        )
    }

    private func liveEntryIDs(_ model: CoordinatorChatModel) -> [String] {
        model.timelineEntries.compactMap { entry in
            if case .item = entry { return entry.id }
            return nil
        }
    }

    private func itemEvent(_ item: CoordinatorChatItem) -> CoordinatorChatTopicEvent {
        CoordinatorChatTopicEvent(generation: "gen-1", update: .item(item))
    }

    private func deltaEvent(itemId: String, seq: UInt64) -> CoordinatorChatTopicEvent {
        CoordinatorChatTopicEvent(generation: "gen-1", update: .delta(CoordinatorChatMessageDelta(
            itemId: itemId, seq: seq, offset: 0, text: "Yes"
        )))
    }

    private func message(
        _ id: String, seq: UInt64, role: CoordinatorChatMessageRole, clientMessageId: String? = nil
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: seq * 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: id, clientMessageId: clientMessageId, messageId: nil, sender: nil
            ))
        )
    }

    private func toolCall(_ id: String, seq: UInt64, updatedSeq: UInt64? = nil) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: updatedSeq ?? seq, tsMs: seq * 1_000,
            kind: .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: .completed,
                title: "Read config", toolKind: .read, input: nil,
                nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Read"
            ))
        )
    }

    private func permission(_ id: String, seq: UInt64) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: seq * 1_000,
            kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "req-\(id)",
                options: [CoordinatorChatPermissionOption(optionId: "a", optionKind: .allowOnce, name: "Yes")],
                resolution: .pending, title: "touch probe", toolKind: .execute,
                input: "touch probe", toolCallId: "toolu_1"
            ))
        )
    }

    private func settle(_ view: NSView, until condition: () -> Bool) {
        let deadline = Date().addingTimeInterval(5)
        repeat {
            view.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.02))
        } while !condition() && Date() < deadline
    }
}
