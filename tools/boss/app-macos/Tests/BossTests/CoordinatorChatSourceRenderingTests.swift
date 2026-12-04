import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatSourceRenderingTests: XCTestCase {
    func testSourceMetadataSurvivesWireDecoding() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-source.sock")
        let kind = try XCTUnwrap(client.parseCoordinatorChatItemKind([
            "type": "turn_boundary", "agent_initiated": true, "origin": "peer",
            "origin_detail": #"{"kind":"peer","name":"Build check","body":"Report from build check"}"#,
        ]))
        guard case let .turnBoundary(boundary) = kind else { return XCTFail("Expected turn source") }
        let source = CoordinatorChatTurnSource(boundary: boundary)
        XCTAssertEqual(source.label, "Message from Build check")
        XCTAssertEqual(source.content, "Report from build check")
        try render(source)
    }

    func testReportUsesAgentActivityNameAboveItsResponse() throws {
        let model = CoordinatorChatModel()
        model.loadFixture(items: BossCoordinatorChatSourceFixtures.items())
        XCTAssertEqual(model.transcriptItems.map(\.id), [
            "agent", "report", "report-reply", "finished", "finished-reply", "unknown", "unknown-reply", "silent",
        ])
        let reportBoundary = try boundary("report", in: model)
        let source = CoordinatorChatTurnSource(boundary: reportBoundary)
        XCTAssertEqual(source.label, "Report from background agent: Check build configuration")
        XCTAssertEqual(source.content, "The app and engine both use Bazel. No changes to build configuration are needed.")
        XCTAssertTrue(reportBoundary.sourceHasResponse)
        try render(source)
    }

    func testTaskNotificationHasCollapsedContentAndNoEmptyTurnWithoutReply() throws {
        let model = CoordinatorChatModel()
        model.loadFixture(items: BossCoordinatorChatSourceFixtures.items())
        let finished = try boundary("finished", in: model)
        let source = CoordinatorChatTurnSource(boundary: finished)
        XCTAssertEqual(source.label, "Background agent finished: Review transcript changes")
        XCTAssertEqual(source.content, "Labels and turn ordering verified.")
        XCTAssertFalse(source.content.contains("<task-notification>"))
        XCTAssertTrue(source.isRecognized)
        XCTAssertTrue(finished.sourceHasResponse)
        try render(source)
        let silent = try boundary("silent", in: model)
        XCTAssertFalse(silent.sourceHasResponse)
        XCTAssertEqual(CoordinatorChatTurnSource(boundary: silent).label, "Background task notification: Background build")
        XCTAssertEqual(model.transcriptItems.filter { $0.id == "silent" }.count, 1)
        try render(CoordinatorChatTurnSource(boundary: silent), hasResponse: false)
    }

    func testWhitespaceOnlyReplyDoesNotCreateAnEmptyTurn() throws {
        let model = CoordinatorChatModel()
        let reply = CoordinatorChatItem(id: "empty", seq: 7, updatedSeq: 7, tsMs: 7000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: " \n", clientMessageId: nil,
                messageId: nil, sender: nil)))
        let notification = try XCTUnwrap(BossCoordinatorChatSourceFixtures.items().last)
        model.loadFixture(items: [reply, notification])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["silent"])
        XCTAssertFalse(try boundary("silent", in: model).sourceHasResponse)
    }

    func testShellCompletionIsNamedAsABackgroundTask() {
        let source = CoordinatorChatTurnSource(boundary: CoordinatorChatTurnBoundaryItem(
            agentInitiated: true, error: nil, origin: .taskNotification, stopReason: "completed",
            originDetail: #"{"kind":"task-notification","body":"<task-notification><summary>Build app</summary><status>completed</status></task-notification>"}"#))
        XCTAssertEqual(source.label, "Background task finished: Build app")
        XCTAssertEqual(source.content, "Build app")
        XCTAssertFalse(source.content.contains("<task-notification>"))
        XCTAssertTrue(source.isRecognized)
    }

    func testRunningTaskNotificationDoesNotClaimCompletion() {
        let source = CoordinatorChatTurnSource(boundary: CoordinatorChatTurnBoundaryItem(
            agentInitiated: true, error: nil, origin: .taskNotification, stopReason: "completed",
            originDetail: #"{"kind":"task-notification","body":"<task-notification><summary>Build app is still running</summary></task-notification>"}"#))
        XCTAssertEqual(source.label, "Background task update: Build app is still running")
    }

    func testUnknownPeerKeepsMessageAndFallbackLabel() throws {
        let model = CoordinatorChatModel()
        model.loadFixture(items: BossCoordinatorChatSourceFixtures.items())
        let source = CoordinatorChatTurnSource(boundary: try boundary("unknown", in: model))
        XCTAssertEqual(source.label, "Message from another agent")
        XCTAssertEqual(source.content, "Please check the remaining details.")
        XCTAssertFalse(source.isRecognized)
        try render(source)
    }

    func testNamedPeerMessageIsNotDuplicatedAndDoesNotCrossHumanPrompt() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-source.sock")
        func item(_ id: String, _ seq: Int, _ kind: [String: Any]) throws -> CoordinatorChatItem {
            try XCTUnwrap(client.parseCoordinatorChatItem([
                "id": id, "seq": seq, "updated_seq": seq, "ts_ms": seq * 1000, "kind": kind,
            ]))
        }
        let model = CoordinatorChatModel()
        model.loadFixture(items: [
            try item("human", 1, ["type": "message", "role": "operator", "text": "Check status"]),
            try item("reply", 2, ["type": "message", "role": "coordinator", "text": "Ready"]),
            try item("end", 3, ["type": "turn_boundary", "origin": "human"]),
            try item("peer", 4, ["type": "message", "role": "peer", "text": "Review done", "sender": "Review session"]),
            try item("peer-reply", 5, ["type": "message", "role": "coordinator", "text": "Thanks"]),
            try item("peer-end", 6, ["type": "turn_boundary", "origin": "peer"]),
        ])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["human", "reply", "end", "peer-end", "peer-reply"])
        let source = CoordinatorChatTurnSource(boundary: try boundary("peer-end", in: model))
        XCTAssertEqual(source.label, "Message from Review session")
        XCTAssertEqual(source.content, "Review done")
    }

    func testIndependentReportIsRetainedWhenItDoesNotTriggerTheReply() throws {
        for reportSeq in [UInt64(1), UInt64(3)] {
            let reply = CoordinatorChatItem(id: "reply", seq: 2, updatedSeq: 2, tsMs: 2000,
                kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Reply to review session",
                    clientMessageId: nil, messageId: nil, sender: nil)))
            let report = CoordinatorChatItem(id: "independent", seq: reportSeq, updatedSeq: reportSeq, tsMs: 1000,
                kind: .message(CoordinatorChatMessageItem(role: .peer, text: "Independent background report",
                    clientMessageId: nil, messageId: nil, sender: "Build check")))
            let end = CoordinatorChatItem(id: "end", seq: 4, updatedSeq: 4, tsMs: 4000,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                    origin: .peer, stopReason: "completed",
                    originDetail: #"{"kind":"peer","name":"Review session","body":"Review request"}"#)))
            let model = CoordinatorChatModel()
            model.loadFixture(items: [reply, report, end])
            XCTAssertEqual(model.transcriptItems.count, 3)
            XCTAssertEqual(try XCTUnwrap(model.transcriptItems.firstIndex { $0.id == "end" }),
                           try XCTUnwrap(model.transcriptItems.firstIndex { $0.id == "reply" }) - 1)
            XCTAssertEqual(model.transcriptItems.first { $0.id == "independent" }, report)
            XCTAssertEqual(CoordinatorChatTurnSource(boundary: try boundary("end", in: model)).content, "Review request")
        }
    }

    func testSourcePrecedesThoughtsAndToolsAndKeepsReportsReceivedDuringThem() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-source.sock")
        let tool = try XCTUnwrap(client.parseCoordinatorChatItemKind([
            "type": "tool_call", "tool_call_id": "check", "title": "Check files", "status": "completed",
        ]))
        let thought = CoordinatorChatItem(id: "thought", seq: 1, updatedSeq: 1, tsMs: 1000,
            kind: .thought(CoordinatorChatThoughtItem(text: "Checking the request")))
        let report = CoordinatorChatItem(id: "report", seq: 2, updatedSeq: 2, tsMs: 2000,
            kind: .message(CoordinatorChatMessageItem(role: .peer, text: "Independent report",
                clientMessageId: nil, messageId: nil, sender: "Build check")))
        let call = CoordinatorChatItem(id: "tool", seq: 3, updatedSeq: 3, tsMs: 3000, kind: tool)
        let reply = CoordinatorChatItem(id: "reply", seq: 4, updatedSeq: 4, tsMs: 4000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Request checked",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let end = CoordinatorChatItem(id: "end", seq: 5, updatedSeq: 5, tsMs: 5000,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                origin: .peer, stopReason: "completed")))
        let model = CoordinatorChatModel()
        model.loadFixture(items: [thought, report, call, reply, end])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["end", "thought", "report", "tool", "reply"])
        XCTAssertEqual(CoordinatorChatTurnSource(boundary: try boundary("end", in: model)).label,
                       "Message from another agent")
        XCTAssertEqual(model.transcriptItems.first { $0.id == "report" }, report)
    }

    func testNestedAgentUsesItsActivityNameEvenWhenItsCardIsGroupedUnderTheParent() throws {
        let parent = try XCTUnwrap(BossCoordinatorChatSourceFixtures.items().first)
        let nested = CoordinatorChatItem(id: "nested", seq: 2, updatedSeq: 2, tsMs: 2000,
            kind: .agent(CoordinatorChatAgentItem(sessionId: "nested-check", name: "Inspect nested files",
                status: .completed, parentSessionId: "build-check", endedTsMs: 3000, latestActivity: nil)))
        let reply = CoordinatorChatItem(id: "reply", seq: 3, updatedSeq: 3, tsMs: 3000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Nested report received",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let end = CoordinatorChatItem(id: "end", seq: 4, updatedSeq: 4, tsMs: 4000,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                origin: .peer, stopReason: "completed",
                originDetail: #"{"kind":"peer","agentId":"nested-check","body":"Nested report"}"#)))
        let model = CoordinatorChatModel()
        model.loadFixture(items: [parent, nested, reply, end])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["agent", "end", "reply"])
        XCTAssertEqual(CoordinatorChatTurnSource(boundary: try boundary("end", in: model)).label,
                       "Report from background agent: Inspect nested files")
    }

    func testRecordedSessionTaskAndPeerShapesRenderHumanReadableContent() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-source.sock")
        let recordedTaskKind = try XCTUnwrap(client.parseCoordinatorChatItemKind([
            "type": "turn_boundary",
            "agent_initiated": true,
            "origin": "task_notification",
            "stop_reason": "completed",
            "origin_detail": #"{"description":"BACKGROUND-DONE-58","kind":"task-notification","producer":"session-task","runId":"0mwxrt7l2-63594418"}"#,
        ]))
        let recordedPeerKind = try XCTUnwrap(client.parseCoordinatorChatItemKind([
            "type": "turn_boundary",
            "agent_initiated": true,
            "origin": "peer",
            "stop_reason": "completed",
            "origin_detail": #"{"kind":"peer","name":"Review peer","verifiedLocal":true,"body":"Peer verification succeeded."}"#,
        ]))
        let reply1 = CoordinatorChatItem(id: "r1", seq: 1, updatedSeq: 1, tsMs: 1000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "The background agent finished and returned `BACKGROUND-DONE-58`.",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let taskBoundary = CoordinatorChatItem(id: "bg-turn", seq: 2, updatedSeq: 2, tsMs: 2000, kind: recordedTaskKind)
        let reply2 = CoordinatorChatItem(id: "r2", seq: 3, updatedSeq: 3, tsMs: 3000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Peer update acknowledged.",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let peerBoundary = CoordinatorChatItem(id: "peer-turn", seq: 4, updatedSeq: 4, tsMs: 4000, kind: recordedPeerKind)

        let model = CoordinatorChatModel()
        model.loadFixture(items: [reply1, taskBoundary, reply2, peerBoundary])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["bg-turn", "r1", "peer-turn", "r2"])

        let taskSource = CoordinatorChatTurnSource(boundary: try boundary("bg-turn", in: model))
        XCTAssertFalse(taskSource.label.contains("session-task"))
        XCTAssertEqual(taskSource.label, "Background task notification: BACKGROUND-DONE-58")
        XCTAssertEqual(taskSource.content, "BACKGROUND-DONE-58")
        XCTAssertTrue(taskSource.isRecognized)
        try render(taskSource)

        let peerSource = CoordinatorChatTurnSource(boundary: try boundary("peer-turn", in: model))
        XCTAssertEqual(peerSource.label, "Message from Review peer")
        XCTAssertEqual(peerSource.content, "Peer verification succeeded.")
        XCTAssertTrue(peerSource.isRecognized)
        try render(peerSource)

        // When a known background agent matches runId, correlate its name and keep the description as content.
        let knownAgent = CoordinatorChatItem(id: "bg-agent", seq: 0, updatedSeq: 0, tsMs: 500,
            kind: .agent(CoordinatorChatAgentItem(sessionId: "0mwxrt7l2-63594418", name: "Run background echo",
                status: .completed, parentSessionId: nil, endedTsMs: 1500, latestActivity: nil)))
        let correlatedModel = CoordinatorChatModel()
        correlatedModel.loadFixture(items: [knownAgent, reply1, taskBoundary])
        let correlatedSource = CoordinatorChatTurnSource(boundary: try boundary("bg-turn", in: correlatedModel))
        XCTAssertEqual(correlatedSource.label, "Background agent finished: Run background echo")
        XCTAssertEqual(correlatedSource.content, "BACKGROUND-DONE-58")
        XCTAssertTrue(correlatedSource.isRecognized)

        // An internal producer without a description or correlated agent falls back to plain wording and logs as unrecognized.
        let bareSessionTask = CoordinatorChatTurnSource(boundary: CoordinatorChatTurnBoundaryItem(
            agentInitiated: true, error: nil, origin: .taskNotification, stopReason: "completed",
            originDetail: #"{"kind":"task-notification","producer":"session-task","runId":"unmatched-run"}"#))
        XCTAssertEqual(bareSessionTask.label, "Background task notification")
        XCTAssertFalse(bareSessionTask.label.contains("session-task"))
        XCTAssertFalse(bareSessionTask.isRecognized)
    }

    func testDedupDoesNotMisattributeAgentAReportToAgentBIdOnlyOrigin() throws {
        let agentA = CoordinatorChatItem(id: "agent-a", seq: 1, updatedSeq: 1, tsMs: 1000,
            kind: .agent(CoordinatorChatAgentItem(sessionId: "sess-a", name: "Agent A",
                status: .completed, parentSessionId: nil, endedTsMs: 2000, latestActivity: nil)))
        let agentB = CoordinatorChatItem(id: "agent-b", seq: 2, updatedSeq: 2, tsMs: 2000,
            kind: .agent(CoordinatorChatAgentItem(sessionId: "sess-b", name: "Agent B",
                status: .completed, parentSessionId: nil, endedTsMs: 3000, latestActivity: nil)))
        let reportA = CoordinatorChatItem(id: "report-a", seq: 3, updatedSeq: 3, tsMs: 3000,
            kind: .message(CoordinatorChatMessageItem(role: .peer, text: "Agent A findings",
                clientMessageId: nil, messageId: nil, sender: "Agent A")))
        let reply = CoordinatorChatItem(id: "reply", seq: 4, updatedSeq: 4, tsMs: 4000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Handled Agent B completion.",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let originB = CoordinatorChatItem(id: "origin-b", seq: 5, updatedSeq: 5, tsMs: 5000,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                origin: .peer, stopReason: "completed",
                originDetail: #"{"kind":"peer","agentId":"sess-b","handback":true}"#)))
        let model = CoordinatorChatModel()
        model.loadFixture(items: [agentA, agentB, reportA, reply, originB])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["agent-a", "agent-b", "report-a", "origin-b", "reply"])
        let sourceB = CoordinatorChatTurnSource(boundary: try boundary("origin-b", in: model))
        XCTAssertEqual(sourceB.label, "Background agent finished: Agent B")
        XCTAssertFalse(sourceB.content.contains("Agent A findings"))
        XCTAssertEqual(model.transcriptItems.first { $0.id == "report-a" }, reportA)
    }

    func testDedupDoesNotMergePeerReportIntoBodylessTaskNotificationFromDifferentProducer() throws {
        let reportA = CoordinatorChatItem(id: "report-a", seq: 1, updatedSeq: 1, tsMs: 1000,
            kind: .message(CoordinatorChatMessageItem(role: .peer, text: "Agent A report",
                clientMessageId: nil, messageId: nil, sender: "Agent A")))
        let reply = CoordinatorChatItem(id: "reply", seq: 2, updatedSeq: 2, tsMs: 2000,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: "Task notification handled.",
                clientMessageId: nil, messageId: nil, sender: nil)))
        let taskEnd = CoordinatorChatItem(id: "task-end", seq: 3, updatedSeq: 3, tsMs: 3000,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(agentInitiated: true, error: nil,
                origin: .taskNotification, stopReason: "completed",
                originDetail: #"{"kind":"task-notification","producer":"Background build","runId":"run-99"}"#)))
        let model = CoordinatorChatModel()
        model.loadFixture(items: [reportA, reply, taskEnd])
        XCTAssertEqual(model.transcriptItems.map(\.id), ["report-a", "task-end", "reply"])
        let taskSource = CoordinatorChatTurnSource(boundary: try boundary("task-end", in: model))
        XCTAssertEqual(taskSource.label, "Background task notification: Background build")
        XCTAssertFalse(taskSource.content.contains("Agent A report"))
        XCTAssertEqual(model.transcriptItems.first { $0.id == "report-a" }, reportA)
    }

    private func boundary(_ id: String, in model: CoordinatorChatModel) throws -> CoordinatorChatTurnBoundaryItem {
        let item = try XCTUnwrap(model.transcriptItems.first { $0.id == id })
        guard case let .turnBoundary(boundary) = item.kind else { throw NSError(domain: "fixture", code: 1) }
        return boundary
    }

    private func render(_ source: CoordinatorChatTurnSource, hasResponse: Bool = true) throws {
        func host(expanded: Bool) -> NSHostingView<some View> {
            NSHostingView(rootView: CoordinatorChatTurnSourceView(source: source, hasResponse: hasResponse)
                .environment(\.coordinatorChatDetailsStartExpanded, expanded)
                .frame(width: 420))
        }
        let collapsed = host(expanded: false)
        collapsed.frame = NSRect(origin: .zero, size: collapsed.fittingSize)
        collapsed.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(collapsed.bitmapImageRepForCachingDisplay(in: collapsed.bounds))
        collapsed.cacheDisplay(in: collapsed.bounds, to: bitmap)
        XCTAssertEqual(bitmap.pixelsWide, 420)
        XCTAssertGreaterThan(bitmap.pixelsHigh, 20)
        let expanded = host(expanded: true)
        expanded.frame = NSRect(origin: .zero, size: expanded.fittingSize)
        expanded.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.05))
        XCTAssertGreaterThan(expanded.fittingSize.height, collapsed.fittingSize.height)
    }
}
