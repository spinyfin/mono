import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers
import XCTest

@testable import BossIOS

/// Builders for chat items and history pages.
enum ChatItems {
    static func item(
        _ id: String, seq: UInt64, _ body: Boss_Client_V1_ChatItem.OneOf_Body?
    ) -> Boss_Client_V1_ChatItem {
        var item = Boss_Client_V1_ChatItem()
        item.id = id
        item.seq = seq
        item.updatedSeq = seq
        item.timestampMs = 1_000 + seq
        item.body = body
        return item
    }

    static func message(
        _ id: String, seq: UInt64, role: Boss_Client_V1_MessageRole = .coordinator, _ text: String = "text"
    ) -> Boss_Client_V1_ChatItem {
        var message = Boss_Client_V1_ChatMessage()
        message.role = role
        message.text = text
        return item(id, seq: seq, .message(message))
    }

    static func activity(
        _ id: String, seq: UInt64, kind: Boss_Client_V1_ActivityKind, call: String? = nil, parent: String? = nil
    ) -> Boss_Client_V1_ChatItem {
        var activity = Boss_Client_V1_ChatActivity()
        activity.kind = kind
        activity.title = id
        if let call { activity.toolCallID = call }
        if let parent { activity.parentItemID = parent }
        return item(id, seq: seq, .activity(activity))
    }

    static func page(
        session: String, startedAtMs: UInt64, _ items: [Boss_Client_V1_ChatItem], next: String = "",
        generationID: String? = nil
    ) -> Boss_Client_V1_ListHistoryResponse {
        var entry = Boss_Client_V1_HistoryEntry()
        entry.sessionID = session
        entry.generationID = generationID ?? "generation-\(session)"
        entry.startedAtMs = startedAtMs
        entry.items = items
        var response = Boss_Client_V1_ListHistoryResponse()
        response.entries = [entry]
        response.nextPageToken = next
        return response
    }
}

final class CoordinatorChatTimelineTests: XCTestCase {
    private func rows(_ items: [Boss_Client_V1_ChatItem]) -> [ChatRow] {
        ChatTimeline.rows(items: items, generationID: "g", isLive: true)
    }

    func testToolCallsNestUnderTheCallTheyName() throws {
        let rows = rows([
            ChatItems.activity("task", seq: 1, kind: .toolCall, call: "a"),
            ChatItems.activity("child", seq: 2, kind: .toolCall, call: "b", parent: "a"),
            ChatItems.activity("grandchild", seq: 3, kind: .toolCall, call: "c", parent: "b"),
            ChatItems.activity("orphan", seq: 4, kind: .toolCall, call: "d", parent: "missing"),
        ])
        XCTAssertEqual(rows.map(\.id), ["task", "orphan"])
        guard case .tool(let task) = try XCTUnwrap(rows.first).content else { return XCTFail("not a tool row") }
        XCTAssertEqual(task.children.map(\.id), ["child"])
        XCTAssertEqual(task.children.first?.children.map(\.id), ["grandchild"])
    }

    func testThoughtsAndUsageAreHiddenAndUnknownBodiesAreNamed() {
        let rows = rows([
            ChatItems.activity("thought", seq: 1, kind: .thought),
            ChatItems.activity("usage", seq: 2, kind: .usage),
            ChatItems.activity("future", seq: 3, kind: .UNRECOGNIZED(99)),
            ChatItems.item("empty", seq: 4, nil),
        ])
        XCTAssertEqual(rows.map(\.id), ["future", "empty"])
        XCTAssertEqual(rows.map(\.content), [.unsupported, .unsupported])
    }

    func testEngineStatusNamesAreRecognised() {
        let expected: [String: ChatActivityStatus] = [
            "pending": .pending, "in_progress": .running, "running": .running, "completed": .completed,
            "failed": .failed, "stopped": .stopped, "unknown": .unknown,
        ]
        for (wire, status) in expected {
            XCTAssertEqual(ChatActivityStatus(wire), status, wire)
        }
    }

    func testEngineNoticeKindsSetTheHeadingAndWarningStyle() {
        let expected: [(wire: String, heading: String, isProblem: Bool)] = [
            ("session_started", "Session started", false),
            ("compaction", "Context compacted", false),
            ("error", "Error", true),
            ("login_required", "Sign-in needed on the Mac", true),
            ("info", "Notice", false),
            ("unknown", "Notice", false),
        ]
        for (wire, heading, isProblem) in expected {
            let kind = ChatNoticeKind(wire)
            XCTAssertEqual(kind.heading, heading, wire)
            XCTAssertEqual(kind.isProblem, isProblem, wire)
        }
    }

    func testOnlyUneventfulTurnEndsAreSilent() {
        var boundary = Boss_Client_V1_TurnBoundary()
        boundary.stopReason = "end_turn"
        XCTAssertNil(ChatTimeline.turnNote(boundary))
        boundary.stopReason = "max_tokens"
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.text, "Turn ended: max tokens")
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.isError, false)
        boundary.error = "model overloaded"
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.text, "model overloaded")
        XCTAssertEqual(ChatTimeline.turnNote(boundary)?.isError, true)
    }

    func testGenerationlessHistorySessionsWithSharedItemIDsStaySeparateWithoutLiveEpoch() {
        var history = ChatHistory()
        history.merge(ChatItems.page(
            session: "import-a", startedAtMs: 10,
            [ChatItems.message("claude-user-1", seq: 1), ChatItems.message("claude-asst-2", seq: 2)],
            generationID: ""))
        history.merge(ChatItems.page(
            session: "import-b", startedAtMs: 20,
            [ChatItems.message("claude-user-1", seq: 1), ChatItems.message("claude-asst-2", seq: 2)],
            generationID: ""))

        let rows = history.rows(including: ConversationProjection())

        XCTAssertEqual(rows.map(\.id), [
            "session/import-a", "import-a/claude-user-1", "import-a/claude-asst-2",
            "session/import-b", "import-b/claude-user-1", "import-b/claude-asst-2",
        ])
    }

    func testCurrentSessionDividerPrecedesMergedHistoryAndLiveRows() {
        var history = ChatHistory()
        history.merge(ChatItems.page(
            session: "old", startedAtMs: 10,
            [ChatItems.message("old-msg", seq: 1)]))
        history.merge(ChatItems.page(
            session: "active", startedAtMs: 20,
            [ChatItems.message("current-old", seq: 2)]))
        let projection = projection(items: [ChatItems.message("live", seq: 3)])

        let rows = history.rows(including: projection)

        XCTAssertEqual(rows.map(\.id), [
            "session/old", "old/old-msg", "session/active", "current-old", "live",
        ])
        XCTAssertFalse(rows[1].isLive)
        XCTAssertFalse(rows[3].isLive)
        XCTAssertTrue(rows[4].isLive)
    }

    func testHistoryMergesPagesOldestFirstWithoutLiveItems() {
        var history = ChatHistory()
        history.merge(
            ChatItems.page(
                session: "new", startedAtMs: 20,
                [ChatItems.message("m3", seq: 3), ChatItems.message("m4", seq: 4)], next: "older"))
        XCTAssertFalse(history.isExhausted)
        history.merge(ChatItems.page(session: "new", startedAtMs: 20, [ChatItems.message("m2", seq: 2)], next: "old"))
        history.merge(ChatItems.page(session: "old", startedAtMs: 10, [ChatItems.message("m1", seq: 1)]))
        XCTAssertTrue(history.isExhausted)

        let rows = history.rows(excluding: [ChatItems.message("m4", seq: 4)])

        XCTAssertEqual(rows.map(\.id), ["session/old", "old/m1", "session/new", "new/m2", "new/m3"])
        XCTAssertFalse(rows.contains { $0.isLive })
        XCTAssertEqual(rows.last?.generationID, "generation-new")
    }

    func testAttachmentsOutsideTheEngineLimitsAreMarked() throws {
        let fine = ChatAttachmentPreparer.prepare(try image(width: 20, height: 20, as: .png))
        XCTAssertEqual(fine.mimeType, "image/png")
        XCTAssertNil(fine.problem)
        let wide = ChatAttachmentPreparer.prepare(try image(width: 8_001, height: 2, as: .png))
        XCTAssertEqual(wide.problem, "Larger than 8000 px")
        XCTAssertEqual(ChatAttachmentPreparer.prepare(Data("not an image".utf8)).problem, "Unsupported image")
        let ninth = ChatAttachmentPreparer.problems(
            (0..<9).map { _ in ChatAttachmentPreparer.prepare(fine.data) })
        XCTAssertEqual(Array(ninth.values), ["Only 8 images per message"])
    }

    func testOtherImageFormatsBecomeOnesTheEngineTakes() throws {
        for (alpha, expected) in [(false, UTType.jpeg), (true, .png)] {
            let converted = ChatAttachmentPreparer.prepare(
                try image(width: 20, height: 20, as: .tiff, alpha: alpha))
            XCTAssertEqual(converted.mimeType, expected.preferredMIMEType)
            XCTAssertNil(converted.problem)
            let source = try XCTUnwrap(CGImageSourceCreateWithData(converted.data as CFData, nil))
            XCTAssertEqual(CGImageSourceGetType(source) as String?, expected.identifier)
        }
    }

    func testEngineRejectionsAreReadByImageIndex() {
        XCTAssertEqual(
            ChatAttachmentPreparer.rejections(
                in: "image attachments rejected: 0:too_large; 1:total_too_large; 2:invalid_dimensions; "
                    + "8:too_many_attachments; 9:unsupported_format"),
            [
                0: "Larger than 3.75 MB", 1: "Images exceed 15 MB together", 2: "Larger than 8000 px",
                8: "Only 8 images per message", 9: "Unsupported image",
            ])
        XCTAssertNil(ChatAttachmentPreparer.rejections(in: "message text is too long"))
    }

    private func image(width: Int, height: Int, as type: UTType, alpha: Bool = true) throws -> Data {
        let context = try XCTUnwrap(
            CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: (alpha ? CGImageAlphaInfo.premultipliedLast : .noneSkipLast).rawValue))
        let output = NSMutableData()
        let destination = try XCTUnwrap(
            CGImageDestinationCreateWithData(output, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(destination, try XCTUnwrap(context.makeImage()), nil)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return output as Data
    }

    // MARK: - Subagent nesting and running counts

    private func agentItem(
        _ id: String,
        seq: UInt64,
        sessionID: String? = nil,
        parentSessionID: String? = nil,
        status: String = "running",
        mode: Boss_Client_V1_AgentLaunchMode? = nil,
        title: String? = nil,
        text: String = "",
        tsMs: UInt64? = nil,
        endedTsMs: UInt64? = nil,
        durationMs: UInt64? = nil
    ) -> Boss_Client_V1_ChatItem {
        var activity = Boss_Client_V1_ChatActivity()
        activity.kind = .agent
        activity.title = title ?? id
        activity.text = text
        activity.status = status
        if let sessionID { activity.sessionID = sessionID }
        if let parentSessionID { activity.parentSessionID = parentSessionID }
        if let mode { activity.launchMode = mode }
        if let endedTsMs { activity.endedTsMs = endedTsMs }
        if let durationMs { activity.durationMs = durationMs }
        var item = ChatItems.item(id, seq: seq, .activity(activity))
        if let tsMs { item.timestampMs = tsMs }
        return item
    }

    private func agentTool(
        _ id: String,
        seq: UInt64,
        callID: String,
        agentSessionID: String? = nil,
        parentCallID: String? = nil,
        status: String = "completed"
    ) -> Boss_Client_V1_ChatItem {
        var activity = Boss_Client_V1_ChatActivity()
        activity.kind = .toolCall
        activity.title = id
        activity.status = status
        activity.toolCallID = callID
        if let agentSessionID { activity.agentSessionID = agentSessionID }
        if let parentCallID { activity.parentItemID = parentCallID }
        return ChatItems.item(id, seq: seq, .activity(activity))
    }

    func testOneAgentKeepsItsToolCallsOutOfTheMainTimeline() throws {
        let rows = rows([
            agentTool("main-1", seq: 1, callID: "m1"),
            agentItem("ag-1", seq: 2, sessionID: "s1", mode: .background, text: "Polling"),
            agentTool("ag-call-1", seq: 3, callID: "a1", agentSessionID: "s1"),
            agentTool("ag-call-2", seq: 4, callID: "a2", agentSessionID: "s1", status: "in_progress"),
            agentTool("main-2", seq: 5, callID: "m2"),
        ])
        XCTAssertEqual(rows.map(\.id), ["main-1", "ag-1", "main-2"])
        guard case .agent(let agent) = rows[1].content else { return XCTFail("expected agent row") }
        XCTAssertEqual(agent.toolCallCount, 2)
        XCTAssertEqual(agent.modeLabel, "Running in the background")
        XCTAssertEqual(agent.latestActivity, "Polling")
        XCTAssertEqual(agent.children.compactMap {
            if case .tool(let tool) = $0 { tool.id } else { nil }
        }, ["ag-call-1", "ag-call-2"])
    }

    func testSeveralAgentsInterleavedWithMainCallsAndNestedAgents() throws {
        let rows = rows([
            agentItem("ag-1", seq: 1, sessionID: "s1", mode: .background),
            agentTool("main-1", seq: 2, callID: "m1"),
            agentItem("ag-2", seq: 3, sessionID: "s2", mode: .foreground),
            agentTool("s1-t1", seq: 4, callID: "c1", agentSessionID: "s1"),
            agentItem("ag-nested", seq: 5, sessionID: "s1-child", parentSessionID: "s1", mode: .foreground),
            agentTool("s2-t1", seq: 6, callID: "c2", agentSessionID: "s2"),
            agentTool("nested-t1", seq: 7, callID: "c3", agentSessionID: "s1-child"),
            agentTool("s1-t2", seq: 8, callID: "c4", agentSessionID: "s1", parentCallID: "m1"),
        ])
        XCTAssertEqual(rows.map(\.id), ["ag-1", "main-1", "ag-2"])
        guard case .agent(let ag1) = rows[0].content,
            case .agent(let ag2) = rows[2].content
        else { return XCTFail("expected agent rows") }

        // Even though s1-t2 named main-1 as parent_item_id, its agent_session_id keeps it in ag-1.
        XCTAssertEqual(ag1.toolCallCount, 3)
        XCTAssertEqual(ag1.children.count, 3)
        XCTAssertEqual(ag2.modeLabel, "Foreground agent")
        XCTAssertEqual(ag2.toolCallCount, 1)

        guard case .agent(let nested) = ag1.children[1] else { return XCTFail("expected nested agent") }
        XCTAssertEqual(nested.id, "ag-nested")
        XCTAssertEqual(nested.toolCallCount, 1)
    }

    func testToolCallBeforeAgentRowStillNestsUnderThatAgent() throws {
        let rows = rows([
            agentTool("early-call", seq: 1, callID: "c1", agentSessionID: "s-late"),
            agentItem("ag-late", seq: 2, sessionID: "s-late", mode: .background),
            agentTool("later-call", seq: 3, callID: "c2", agentSessionID: "s-late"),
        ])
        XCTAssertEqual(rows.map(\.id), ["ag-late"])
        guard case .agent(let agent) = rows[0].content else { return XCTFail("expected agent row") }
        XCTAssertEqual(agent.toolCallCount, 2)
    }

    func testCallsForUnloadedAgentGroupUnderOneAgentWorkRow() throws {
        let rows = rows([
            agentTool("main-1", seq: 1, callID: "m1"),
            agentTool("u1", seq: 2, callID: "c1", agentSessionID: "missing-agent"),
            agentTool("main-2", seq: 3, callID: "m2"),
            agentTool("u2", seq: 4, callID: "c2", agentSessionID: "missing-agent", status: "in_progress"),
        ])
        XCTAssertEqual(rows.map(\.id), ["main-1", "unloaded-agent/missing-agent", "main-2"])
        guard case .agent(let placeholder) = rows[1].content else { return XCTFail("expected placeholder agent") }
        XCTAssertTrue(placeholder.isUnloadedPlaceholder)
        XCTAssertEqual(placeholder.displayName, "Agent work")
        XCTAssertEqual(placeholder.toolCallCount, 2)
        XCTAssertEqual(placeholder.latestActivity, "u2 · Running")
    }

    func testAgentNestingWorksInEarlierHistory() throws {
        var history = ChatHistory()
        history.merge(
            ChatItems.page(
                session: "old", startedAtMs: 10,
                [
                    agentItem("ag", seq: 1, sessionID: "s1", mode: .background),
                    agentTool("call", seq: 2, callID: "c1", agentSessionID: "s1"),
                    agentTool("unloaded", seq: 3, callID: "c2", agentSessionID: "s-earlier"),
                ]))
        let rows = history.rows(excluding: [])
        XCTAssertEqual(rows.map(\.id), ["session/old", "old/ag", "old/unloaded-agent/s-earlier"])
        guard case .agent(let ag) = rows[1].content else { return XCTFail("expected agent row") }
        XCTAssertEqual(ag.toolCallCount, 1)
    }

    func testPermissionRequestFromAgentStaysVisibleInMainChat() {
        var permission = Boss_Client_V1_PermissionRequest()
        permission.requestID = "perm-1"
        permission.title = "Run rm?"
        permission.toolCallID = "a1"
        permission.resolution = .pending
        let rows = rows([
            agentItem("ag-1", seq: 1, sessionID: "s1", mode: .background),
            agentTool("ag-call", seq: 2, callID: "a1", agentSessionID: "s1"),
            ChatItems.item("perm", seq: 3, .permission(permission)),
        ])
        XCTAssertEqual(rows.map(\.id), ["ag-1", "perm"])
    }

    func testMissingFieldsFromOlderEnginePreserveLegacyBehavior() throws {
        let rows = rows([
            agentItem("old-agent", seq: 1, sessionID: nil, status: "running", mode: nil, text: "Working"),
            ChatItems.activity("old-tool", seq: 2, kind: .toolCall, call: "t1"),
            ChatItems.activity("old-child", seq: 3, kind: .toolCall, call: "t2", parent: "t1"),
        ])
        XCTAssertEqual(rows.map(\.id), ["old-agent", "old-tool"])
        guard case .agent(let agent) = rows[0].content else { return XCTFail("expected agent row") }
        XCTAssertNil(agent.sessionID)
        XCTAssertNil(agent.modeLabel)
        XCTAssertEqual(agent.toolCallCount, 0)
        XCTAssertEqual(ChatRunningAgentsSummary(state: Boss_Client_V1_ConversationState()).label, nil)
    }

    func testBackgroundSnapshotSeparatesForegroundBackgroundAndUnknown() {
        let nowMs: UInt64 = 1_800_000_000_000
        let items = [
            agentItem("bg-run", seq: 1, sessionID: "bg1", status: "running", mode: .background, tsMs: nowMs - 60_000),
            agentItem("fg-run", seq: 2, sessionID: "fg1", status: "running", mode: .foreground, tsMs: nowMs - 30_000),
            agentItem("unk-run", seq: 3, sessionID: "u1", status: "running", mode: .unknown, tsMs: nowMs - 10_000),
            agentItem("unk-done", seq: 4, sessionID: "u2", status: "completed", mode: .unknown, tsMs: nowMs - 90_000, endedTsMs: nowMs - 5_000),
            agentItem("bg-recent", seq: 5, sessionID: "bg2", status: "completed", mode: .background, tsMs: nowMs - 300_000, endedTsMs: nowMs - 60_000, durationMs: 240_000),
            agentItem("bg-stale", seq: 6, sessionID: "bg3", status: "completed", mode: .background, tsMs: nowMs - 4_000_000, endedTsMs: nowMs - 1_801_000),
            agentItem("bg-nodate", seq: 7, sessionID: "bg4", status: "completed", mode: .background, tsMs: nowMs - 50_000),
        ]
        let snapshot = ChatBackgroundAgentsSnapshot.make(items: items, nowMs: nowMs)
        XCTAssertEqual(snapshot.running.map(\.id), ["bg1", "u1"])
        XCTAssertEqual(snapshot.recent.map(\.id), ["bg2"])
        XCTAssertEqual(snapshot.recent.first?.durationLabel(now: Date(timeIntervalSince1970: Double(nowMs) / 1_000)), "took 4m 0s")
    }

    func testRosterShowsAgentsOutsideLoadedWindowAndPartialCoverage() {
        let first = agentItem("first", seq: 1, sessionID: "s1", mode: .background)
        let second = agentItem("second", seq: 2, sessionID: "s2", mode: .unknown)
        var state = Boss_Client_V1_ConversationState()
        state.runningBackgroundAgentCount = 1
        state.runningUnknownAgentCount = 1
        state.agentRoster.items = [first, second]
        for loaded in [[], [first]] {
            let result = ChatBackgroundAgentsSnapshot.make(items: loaded, state: state, nowMs: 10_000)
            XCTAssertEqual(result.snapshot.running.map(\.id), ["s1", "s2"])
            XCTAssertEqual(result.missingRunning, 0)
        }
        state.agentRoster.items = [first]
        state.agentRoster.omittedRunningCount = 1
        let limited = ChatBackgroundAgentsSnapshot.make(items: [], state: state, nowMs: 10_000)
        XCTAssertEqual(limited.missingRunning, 1)
        state.clearAgentRoster()
        let olderEngine = ChatBackgroundAgentsSnapshot.make(items: [], state: state, nowMs: 10_000)
        XCTAssertEqual(olderEngine.missingRunning, 2)
        let olderPartial = ChatBackgroundAgentsSnapshot.make(items: [first], state: state, nowMs: 10_000)
        XCTAssertEqual(olderPartial.missingRunning, 1)
    }

    func testHistoryAgentTakesOwnershipOfLivePlaceholderCalls() {
        let call = agentTool("call", seq: 2, callID: "c1", agentSessionID: "s1")
        let projection = projection(items: [call])
        var history = ChatHistory()
        guard case .agent(let placeholder) = history.rows(including: projection).first?.content else {
            return XCTFail("expected unloaded agent")
        }
        XCTAssertTrue(placeholder.isUnloadedPlaceholder)
        history.merge(ChatItems.page(session: "active", startedAtMs: 1, [
            agentItem("agent", seq: 1, sessionID: "s1", mode: .background)
        ]))
        let rows = history.rows(including: projection)
        XCTAssertEqual(rows.map(\.id), ["session/active", "agent"])
        guard case .agent(let agent) = rows[1].content else { return XCTFail("expected agent") }
        XCTAssertFalse(agent.isUnloadedPlaceholder)
        XCTAssertEqual(agent.toolCallCount, 1)
        XCTAssertEqual(rows[1].generationID, "generation-active")
    }

    func testLiveAgentTakesOwnershipOfHistoricalCallsAndKeepsActions() {
        let agent = agentItem("agent", seq: 1, sessionID: "s1", mode: .background)
        var permission = Boss_Client_V1_PermissionRequest()
        permission.requestID = "permission"
        let livePermission = ChatItems.item("permission", seq: 4, .permission(permission))
        let projection = projection(items: [agent, livePermission])
        var image = Boss_Client_V1_ChatImage()
        image.imageID = "image-id"
        var imageMessage = ChatItems.message("image-message", seq: 3)
        imageMessage.message.images = [image]
        var history = ChatHistory()
        history.merge(ChatItems.page(session: "active", startedAtMs: 1, [
            agentItem("agent", seq: 1, sessionID: "s1", status: "completed", mode: .background),
            agentTool("call", seq: 2, callID: "c1", agentSessionID: "s1"),
            imageMessage,
        ]))
        let rows = history.rows(including: projection)
        XCTAssertEqual(rows.map(\.id), ["session/active", "agent", "image-message", "permission"])
        guard case .agent(let resolved) = rows[1].content else { return XCTFail("expected agent") }
        XCTAssertEqual(resolved.toolCallCount, 1)
        XCTAssertEqual(resolved.status, .running)
        guard case .message(let message) = rows[2].content else { return XCTFail("expected image message") }
        XCTAssertEqual(message.images, [image])
        XCTAssertTrue(rows[1].isLive)
        XCTAssertFalse(rows[2].isLive)
        XCTAssertEqual(rows[2].generationID, "generation-active")
        XCTAssertTrue(rows[3].isLive)
        XCTAssertEqual(rows[3].content, .permission(permission))
    }

    private func projection(items: [Boss_Client_V1_ChatItem]) -> ConversationProjection {
        var snapshot = Boss_Client_V1_ConversationSnapshot()
        snapshot.items = items
        var frame = Boss_Client_V1_ConversationFrame()
        frame.cursor.epochID = "generation-active"
        frame.cursor.seq = items.map(\.updatedSeq).max() ?? 0
        frame.body = .snapshot(snapshot)
        var projection = ConversationProjection()
        _ = projection.apply(frame)
        return projection
    }

    func testRunningAgentsSummaryLabelsMatchMac() {
        XCTAssertNil(ChatRunningAgentsSummary(backgroundCount: 0, unknownCount: 0).label)
        XCTAssertEqual(ChatRunningAgentsSummary(backgroundCount: 1, unknownCount: 0).label, "1 background agent running")
        XCTAssertEqual(ChatRunningAgentsSummary(backgroundCount: 2, unknownCount: 0).label, "2 background agents running")
        XCTAssertEqual(ChatRunningAgentsSummary(backgroundCount: 0, unknownCount: 1).label, "1 agent running")
        XCTAssertEqual(ChatRunningAgentsSummary(backgroundCount: 0, unknownCount: 2).label, "2 agents running")
        XCTAssertEqual(
            ChatRunningAgentsSummary(backgroundCount: 2, unknownCount: 1).label,
            "2 background agents running · 1 other agent running")
    }
}
