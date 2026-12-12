import Foundation

/// Quiet capture of agent rows before and after coordinator turn completion.
@MainActor
enum BossCoordinatorChatAgentFixtures {
    static func load(into model: CoordinatorChatModel, foreground: Bool = false) {
        let now = UInt64(Date().timeIntervalSince1970 * 1000)
        func item(_ id: String, _ seq: UInt64, _ kind: CoordinatorChatItemKind) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: now - 42_000, kind: kind)
        }
        func agent(_ id: String, name: String, status: CoordinatorChatAgentStatus) -> CoordinatorChatItemKind {
            let activity: String = switch status {
            case .running: foreground ? "Search quota notices · running" : "Read build output · running"
            case .completed: "Inspect source files · completed"
            case .failed: "Could not start dependency check"
            case .stopped: "Stopped before first tool call"
            case .unknown: "Activity unavailable"
            }
            return .agent(CoordinatorChatAgentItem(
                sessionId: id, name: name, status: status, parentSessionId: nil,
                endedTsMs: status == .running ? nil : now - 12_000,
                latestActivity: activity, launchMode: foreground ? .foreground : .background,
                durationMs: status == .running ? nil : 12_345
            ))
        }
        func tool(_ id: String, owner: String, title: String, status: CoordinatorChatToolStatus) -> CoordinatorChatItemKind {
            .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: status, title: title, toolKind: .execute,
                input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: id == "a" ? "legacy-launch" : nil, toolName: "Bash",
                agentSessionId: owner
            ))
        }
        func legacy(_ id: String, status: CoordinatorChatToolStatus, output: String) -> CoordinatorChatItemKind {
            .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: status, title: "Inspect source",
                toolKind: .think, input: "{\"prompt\":\"Inspect source\",\"run_in_background\":false}",
                nonExecutionKind: status == .failed ? "refused" : nil, output: output,
                parentToolCallId: nil, toolName: "Agent"
            ))
        }
        if foreground {
            model.loadFixture(items: [
                item("question", 1, .message(CoordinatorChatMessageItem(
                    role: .operator, text: "Find where quota notices live.",
                    clientMessageId: nil, messageId: nil, sender: nil
                ))),
                item("agent-running", 2, agent("running", name: "Find where quota notices live", status: .running)),
                item("tool-a", 3, tool("a", owner: "running", title: "Search quota notices", status: .inProgress)),
            ], state: CoordinatorChatConnectionState(
                authState: .authenticated, cancelRequested: false, lastSeq: 3, phase: .working,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: "claude-agent-acp", agentVersion: nil, mode: "auto", model: nil,
                sessionId: "capture-agents", usage: nil
            ))
            model.loadSendFixture(draft: "", outgoing: [CoordinatorChatOutgoingMessage(
                clientMessageId: "queued", text: "Also check the warning text.", status: .queued
            )])
            return
        }
        model.loadFixture(items: [
            item("agent-running", 1, agent("running", name: "Check the build and test results", status: .running)),
            item("agent-running-2", 12, agent("running-2", name: "Review the open pull requests", status: .running)),
            item("reply", 2, .message(CoordinatorChatMessageItem(
                role: .coordinator, text: "The checks are running in the background. I’ll report the results when they finish.",
                clientMessageId: nil, messageId: nil, sender: nil
            ))),
            item("turn", 3, .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: false, error: nil, origin: .human, stopReason: "end_turn"
            ))),
            item("tool-a", 4, tool("a", owner: "running", title: "Run Bazel tests", status: .completed)),
            item("tool-b", 5, tool("b", owner: "running", title: "Read build output", status: .inProgress)),
            item("agent-done", 6, agent("done", name: "Inspect source files", status: .completed)),
            item("tool-c", 7, tool("c", owner: "done", title: "Inspect source files", status: .completed)),
            item("agent-failed", 8, agent("failed", name: "Check unavailable dependency", status: .failed)),
            item("agent-stopped", 9, agent("stopped", name: "Search older revisions", status: .stopped)),
            item("legacy-failed", 10, legacy("legacy-failed", status: .failed, output: "Agent launch failed: unavailable")),
            item("legacy-result", 11, legacy("legacy-result", status: .completed, output: "Found the relevant source file")),
        ], state: CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 12, phase: .idle,
            supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: "claude-agent-acp", agentVersion: "0.110.0", mode: "auto", model: nil,
            sessionId: "capture-agents", usage: nil
        ))
    }
}
