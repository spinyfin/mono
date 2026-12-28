import Foundation
import XCTest
@testable import Boss

final class CoordinatorChatAgentTests: XCTestCase {
    @MainActor
    func testChildToolsAfterTurnEndStayNestedAcrossFetchAndLiveUpdates() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-agent.sock")
        let model = CoordinatorChatModel()
        model.loadFixture(generation: "agents", items: [])
        func item(_ id: String, seq: Int, updated: Int? = nil, kind: [String: Any]) throws -> CoordinatorChatItem {
            try XCTUnwrap(client.parseCoordinatorChatItem([
                "id": id, "seq": seq, "updated_seq": updated ?? seq, "ts_ms": seq * 1000, "kind": kind,
            ]))
        }
        func apply(_ item: CoordinatorChatItem) {
            model.apply(CoordinatorChatTopicEvent(generation: "agents", update: .item(item)))
        }
        let running: [String: Any] = [
            "type": "agent", "session_id": "child", "name": "Check build", "status": "running",
        ]
        apply(try item("agent", seq: 1, kind: running))
        apply(try item("end", seq: 2, kind: ["type": "turn_boundary", "stop_reason": "end_turn"]))
        XCTAssertEqual(model.runningAgentCount, 1)
        XCTAssertEqual(model.statusSummary.runningAgentsLabel, "1 agent running")

        let child = try item("tool", seq: 3, kind: [
            "type": "tool_call", "tool_call_id": "bash", "title": "bazel test", "status": "completed",
            "agent_session_id": "child",
        ])
        apply(child)
        XCTAssertEqual(model.transcriptItems.map(\.id), ["agent", "end"])
        XCTAssertEqual(model.agentDescendants(of: model.items[0]), [child])

        let fetched = CoordinatorChatModel()
        fetched.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "agents", items: model.items, lastSeq: 3,
            state: .initial, inProgress: nil
        )), requestId: nil)
        XCTAssertEqual(fetched.transcriptItems, model.transcriptItems)
        XCTAssertEqual(fetched.runningAgentCount, 1)
        XCTAssertEqual(fetched.agentDescendants(of: fetched.items[0]), [child])

        for status in ["completed", "failed", "stopped"] {
            let ended = try item("agent", seq: 1, updated: 4, kind: running.merging([
                "status": status, "ended_ts_ms": 4000, "duration_ms": 2345, "latest_activity": "bazel test · completed",
            ]) { _, new in new })
            let replay = CoordinatorChatModel()
            replay.loadFixture(generation: "agents", items: model.items)
            replay.apply(CoordinatorChatTopicEvent(generation: "agents", update: .item(ended)))
            XCTAssertEqual(replay.transcriptItems.map(\.id), ["agent", "end"])
            XCTAssertEqual(replay.transcriptItems[0].agent?.status.rawValue, status)
            XCTAssertEqual(replay.transcriptItems[0].agent?.endedTsMs, 4000)
            XCTAssertEqual(replay.transcriptItems[0].agent?.durationMs, 2345)
            XCTAssertEqual(replay.runningAgentCount, 0)
            XCTAssertNil(replay.statusSummary.runningAgentsLabel)
            XCTAssertEqual(replay.agentDescendants(of: ended), [child])
        }
    }

    @MainActor
    func testLegacyLaunchCompletionDoesNotClaimBackgroundAgentFinished() {
        let launch = CoordinatorChatToolCallItem(
            toolCallId: "launch", blockedByAutoMode: false, status: .completed, title: "Check files",
            toolKind: .think, input: "{\"run_in_background\":true}", nonExecutionKind: nil,
            output: "Async agent launched successfully", parentToolCallId: nil, toolName: "Agent"
        )
        XCTAssertEqual(CoordinatorChatAgentItem.legacy(launch)?.status, .unknown)
        XCTAssertEqual(CoordinatorChatAgentItem.legacy(launch)?.launchMode, .background)
        let child = CoordinatorChatToolCallItem(
            toolCallId: "child", blockedByAutoMode: false, status: .completed, title: "Read file",
            toolKind: .read, input: nil, nonExecutionKind: nil, output: nil,
            parentToolCallId: "launch", toolName: "Read"
        )
        let parentItem = CoordinatorChatItem(id: "launch", seq: 1, updatedSeq: 2, tsMs: 1000, kind: .toolCall(launch))
        let childItem = CoordinatorChatItem(id: "child", seq: 3, updatedSeq: 4, tsMs: 3000, kind: .toolCall(child))
        let model = CoordinatorChatModel()
        model.loadFixture(items: [parentItem, childItem])
        XCTAssertEqual(model.transcriptItems, [parentItem])
        XCTAssertEqual(model.agentDescendants(of: parentItem), [childItem])
    }

    func testLegacyLaunchModeFollowsTheToolsBackgroundDefault() throws {
        func legacy(_ input: String?, _ status: CoordinatorChatToolStatus) throws -> CoordinatorChatAgentItem {
            try XCTUnwrap(CoordinatorChatAgentItem.legacy(CoordinatorChatToolCallItem(
                toolCallId: "launch", blockedByAutoMode: false, status: status, title: "Build app",
                toolKind: .think, input: input, nonExecutionKind: nil,
                output: nil, parentToolCallId: nil, toolName: "Agent"
            )))
        }
        let omitted = try legacy(#"{"prompt":"Build"}"#, .inProgress)
        XCTAssertEqual(omitted.launchMode, .background)
        XCTAssertEqual(omitted.modeLabel(), "Running in the background")
        // The launch call returning does not mean that the agent finished.
        XCTAssertEqual(try legacy(#"{"prompt":"Build"}"#, .completed).status, .unknown)
        XCTAssertEqual(try legacy(#"{"prompt":"Build"}"#, .failed).status, .failed)
        XCTAssertEqual(try legacy(#"{"run_in_background":false}"#, .inProgress).launchMode, .foreground)
        for input in [nil, "broken", #"{"run_in_background":"true"}"#] {
            let unknown = try legacy(input, .inProgress)
            XCTAssertEqual(unknown.launchMode, .unknown)
            XCTAssertNil(unknown.modeLabel())
        }
    }

    func testStatusTextLeavesOutAToolCountThatIsNotKnown() {
        let agent = CoordinatorChatAgentItem(
            sessionId: "child", name: "Build app", status: .running,
            parentSessionId: nil, endedTsMs: nil, latestActivity: nil
        )
        XCTAssertEqual(agent.statusText(elapsed: "8m 4s", toolCallCount: 0), "running · 8m 4s")
        XCTAssertEqual(agent.statusText(elapsed: "8m 4s", toolCallCount: 1), "running · 8m 4s · 1 tool call")
        XCTAssertEqual(agent.statusText(elapsed: "8m 4s", toolCallCount: 12), "running · 8m 4s · 12 tool calls")
    }

    @MainActor
    func testNestedAgentSummaryExcludesSiblingTools() {
        func agent(_ id: String, parent: String?, seq: UInt64) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 1000, kind: .agent(
                CoordinatorChatAgentItem(sessionId: id, name: id, status: .running,
                                         parentSessionId: parent, endedTsMs: nil, latestActivity: nil)
            ))
        }
        func tool(_ id: String, owner: String, seq: UInt64) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 1000, kind: .toolCall(
                CoordinatorChatToolCallItem(
                    toolCallId: id, blockedByAutoMode: false, status: .completed, title: id,
                    toolKind: .read, input: nil, nonExecutionKind: nil, output: nil,
                    parentToolCallId: nil, toolName: "Read", agentSessionId: owner
                )
            ))
        }
        let parent = agent("parent", parent: nil, seq: 1)
        let nested = agent("nested", parent: "parent", seq: 2)
        let nestedTool = tool("nested-tool", owner: "nested", seq: 3)
        let siblingTool = tool("sibling-tool", owner: "parent", seq: 4)
        let model = CoordinatorChatModel()
        model.loadFixture(generation: "agents", items: [parent, nested, nestedTool, siblingTool])
        XCTAssertEqual(model.transcriptItems, [parent])
        XCTAssertEqual(model.runningAgentCount, 2)
        XCTAssertEqual(model.statusSummary.runningAgentsLabel, "2 agents running")
        XCTAssertEqual(model.agentDescendants(of: parent), [nested, nestedTool, siblingTool])
        XCTAssertEqual(CoordinatorChatAgentItem.descendants(of: nested, in: model.items), [nestedTool])
        let parentBox = model.liveAgentBox(for: parent)
        let nestedBox = model.liveAgentBox(for: nested)
        let unrelated = agent("unrelated", parent: nil, seq: 5)
        let unrelatedBox = model.liveAgentBox(for: unrelated)
        let appended = tool("appended", owner: "nested", seq: 6)
        model.apply(CoordinatorChatTopicEvent(generation: "agents", update: .item(unrelated)))
        model.apply(CoordinatorChatTopicEvent(generation: "agents", update: .item(appended)))
        XCTAssertEqual(parentBox?.descendants, [nested, nestedTool, siblingTool, appended])
        XCTAssertEqual(nestedBox?.descendants, [nestedTool, appended])
        XCTAssertEqual(unrelatedBox?.descendants, [])
    }

    @MainActor
    func testLiveBoxesTrackOwnershipRemovalAndBulkReplacement() throws {
        let client = EngineClient(socketPath: "/tmp/unused-chat-box.sock")
        func item(_ id: String, _ seq: Int, _ kind: [String: Any]) throws -> CoordinatorChatItem {
            try XCTUnwrap(client.parseCoordinatorChatItem([
                "id": id, "seq": 1, "updated_seq": seq, "ts_ms": 1000, "kind": kind,
            ]))
        }
        let agent = try item("agent", 1, ["type": "agent", "session_id": "owner", "name": "Inspect", "status": "running"])
        let child = try item("child", 2, ["type": "tool_call", "tool_call_id": "child", "title": "Read",
                                          "status": "completed", "agent_session_id": "owner"])
        let model = CoordinatorChatModel()
        model.loadFixture(generation: "boxes", items: [agent, child])
        let box = try XCTUnwrap(model.liveAgentBox(for: agent))
        func apply(_ value: CoordinatorChatItem) {
            model.apply(CoordinatorChatTopicEvent(generation: "boxes", update: .item(value)))
        }
        let unrelated = try item("message", 3, ["type": "message", "role": "coordinator", "text": "Hello"])
        apply(unrelated)
        XCTAssertTrue(model.liveAgentBox(for: agent) === box)
        XCTAssertEqual(box.descendants, [child])
        let detached = try item("child", 4, ["type": "tool_call", "tool_call_id": "child", "title": "Read", "status": "completed"])
        apply(detached)
        XCTAssertEqual(box.descendants, [])
        model.loadFixture(generation: "boxes", items: [agent, child])
        XCTAssertEqual(box.descendants, [child])
        let replacement = try item("agent", 5, ["type": "message", "role": "coordinator", "text": "Finished"])
        apply(replacement)
        let restarted = try item("agent", 6, ["type": "agent", "session_id": "owner", "name": "Inspect", "status": "running"])
        apply(restarted)
        XCTAssertFalse(model.liveAgentBox(for: agent) === box, "Removing an agent must evict its cached box")
    }

    @MainActor
    func testUnresolvedOwnersFallBackToTranscriptRows() {
        let client = EngineClient(socketPath: "/tmp/unused-chat-owner.sock")
        let kinds: [[String: Any]] = [
            ["type": "tool_call", "tool_call_id": "skill", "tool_name": "Skill", "title": "Skill", "status": "completed"],
            ["type": "tool_call", "tool_call_id": "child", "parent_tool_call_id": "skill", "title": "Read", "status": "completed"],
            ["type": "tool_call", "tool_call_id": "orphan", "agent_session_id": "missing", "title": "Search", "status": "completed"],
        ]
        let items = kinds.enumerated().compactMap { index, kind in
            client.parseCoordinatorChatItem([
                "id": "item-\(index)", "seq": index + 1, "updated_seq": index + 1, "ts_ms": 1000, "kind": kind,
            ])
        }
        XCTAssertEqual(items.count, 3)
        let model = CoordinatorChatModel()
        model.loadFixture(items: items)
        XCTAssertEqual(model.transcriptItems, items)
    }

    @MainActor
    func testLegacyLaunchDetailsRetainFailureAndForegroundResult() {
        for (status, output, notRun) in [
            (CoordinatorChatToolStatus.failed, "Agent launch failed: unavailable", "refused"),
            (.completed, "Found the relevant source file", ""),
        ] {
            let tool = CoordinatorChatToolCallItem(
                toolCallId: "launch", blockedByAutoMode: false, status: status, title: "Inspect source",
                toolKind: .think, input: "{\"prompt\":\"Inspect source\",\"run_in_background\":false}",
                nonExecutionKind: notRun.isEmpty ? nil : notRun, output: output,
                parentToolCallId: nil, toolName: "Agent"
            )
            let presentation = CoordinatorChatToolPresentation(tool)
            XCTAssertEqual(presentation.output?.body, output)
            XCTAssertEqual(presentation.input?.body, tool.input)
            XCTAssertEqual(presentation.notRunLabel, notRun.isEmpty ? nil : "Not run · refused")
            XCTAssertEqual(CoordinatorChatAgentItem.legacy(tool)?.status, status == .failed ? .failed : .completed)
            XCTAssertEqual(CoordinatorChatAgentItem.legacy(tool)?.launchMode, .foreground)
        }
    }
    @MainActor
    func testLaunchModeMapsToWaitingQueueAndFooterWithoutTimingInference() throws {
        let client = EngineClient(socketPath: "/tmp/unused-launch-mode.sock")
        for (wire, mode) in [("foreground", CoordinatorChatAgentLaunchMode.foreground),
                             ("background", .background), ("unknown", .unknown), ("future", .unknown)] {
            let item = try XCTUnwrap(client.parseCoordinatorChatItem([
                "id": "agent", "seq": 1, "updated_seq": 1, "ts_ms": 1000,
                "kind": ["type": "agent", "session_id": "child", "name": "Find quota notices",
                         "status": "running", "launch_mode": wire],
            ]))
            XCTAssertEqual(item.agent?.launchMode, mode)
            let model = CoordinatorChatModel()
            model.loadFixture(items: [item], state: agentState(.working))
            XCTAssertEqual(model.waitingAgents.count, mode == .foreground ? 1 : 0)
            XCTAssertEqual(model.statusSummary.title, mode == .foreground ? "Working (waiting on agent)" : "Working")
            let base = "Queued — waiting for the coordinator to receive this message"
            XCTAssertEqual(model.queuedMessageLabel, mode == .foreground ? "\(base) (waiting on agent: Find quota notices)" : base)
            XCTAssertEqual(model.statusSummary.runningAgentsLabel, mode == .background ? "1 background agent running" :
                mode == .unknown ? "1 agent running" : nil)
            if mode == .foreground {
                XCTAssertEqual(item.agent?.modeLabel(coordinatorIsWaiting: true), "Coordinator is waiting on this agent")
            }
            if mode == .background { XCTAssertEqual(item.agent?.modeLabel(), "Running in the background") }
            if mode == .unknown { XCTAssertNil(try XCTUnwrap(item.agent).modeLabel(), "the name heads the card") }
            model.loadFixture(items: [item], state: agentState(.idle))
            XCTAssertTrue(model.waitingAgents.isEmpty)
            XCTAssertEqual(model.statusSummary.title, "Idle")
            XCTAssertEqual(model.queuedMessageLabel, base)
        }
    }

    @MainActor
    func testTerminalNestedAndPreviousTurnAgentsDoNotBlockCoordinator() {
        let model = CoordinatorChatModel()
        func item(_ status: CoordinatorChatAgentStatus, parent: String? = nil) -> CoordinatorChatItem {
            CoordinatorChatItem(id: "agent", seq: 1, updatedSeq: 1, tsMs: 1000, kind: .agent(
                CoordinatorChatAgentItem(sessionId: "child", name: "Inspect", status: status,
                    parentSessionId: parent, endedTsMs: nil, latestActivity: nil, launchMode: .foreground)
            ))
        }
        for status in [CoordinatorChatAgentStatus.completed, .failed, .stopped, .unknown] {
            model.loadFixture(items: [item(status)], state: agentState(.working))
            XCTAssertTrue(model.waitingAgents.isEmpty)
        }
        model.loadFixture(items: [item(.running, parent: "background-parent")], state: agentState(.working))
        XCTAssertTrue(model.waitingAgents.isEmpty)
        let boundary = CoordinatorChatItem(id: "end", seq: 2, updatedSeq: 2, tsMs: 2000, kind: .turnBoundary(
            CoordinatorChatTurnBoundaryItem(agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn")
        ))
        model.loadFixture(items: [item(.running), boundary], state: agentState(.working))
        XCTAssertTrue(model.waitingAgents.isEmpty)
    }

    @MainActor
    func testCodexMixedModesAndResumedGenerationsKeepFooterCountsHonest() throws {
        let client = EngineClient(socketPath: "/tmp/unused-codex-modes.sock")
        func item(_ id: String, status: String, mode: String?) throws -> CoordinatorChatItem {
            var kind: [String: Any] = ["type": "agent", "session_id": id, "name": id, "status": status]
            if let mode { kind["launch_mode"] = mode }
            return try XCTUnwrap(client.parseCoordinatorChatItem([
                "id": id, "seq": 1, "updated_seq": 1, "ts_ms": 1000, "kind": kind,
            ]))
        }
        let old = try item("child", status: "completed", mode: "background")
        let resumed = try item("child:generation:2", status: "running", mode: "background")
        let missing = try item("missing", status: "running", mode: nil)
        let unsupported = try item("future", status: "running", mode: "future")
        let foreground = try item("foreground", status: "running", mode: "foreground")
        let model = CoordinatorChatModel()
        model.loadFixture(items: [old, resumed, missing, unsupported, foreground])
        XCTAssertEqual(model.backgroundAgentCount, 1)
        XCTAssertEqual(model.unknownRunningAgentCount, 2)
        XCTAssertEqual(model.statusSummary.runningAgentsLabel,
                       "1 background agent running · 2 other agents running")
        XCTAssertEqual(model.backgroundAgentsSnapshot().running.map(\.id).sorted(),
                       ["child:generation:2", "future", "missing"])
        XCTAssertTrue(model.waitingAgents.isEmpty)
        let ended = try item("child:generation:2", status: "failed", mode: "background")
        model.loadFixture(items: [old, ended, missing, unsupported, foreground])
        XCTAssertEqual(model.backgroundAgentCount, 0)
        XCTAssertEqual(model.unknownRunningAgentCount, 2)
    }

    private func agentState(_ phase: CoordinatorChatConnectionPhase) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 1, phase: phase,
            supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: "claude-agent-acp", agentVersion: nil, mode: nil, model: nil,
            sessionId: "root", usage: nil
        )
    }

}
