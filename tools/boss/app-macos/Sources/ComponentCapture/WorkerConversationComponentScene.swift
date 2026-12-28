import SwiftUI

/// The real `WorkerConversationPane` over a stand-in for the engine that
/// answers every page request with a fixture conversation.
@MainActor
enum WorkerConversationComponentScene {
    static let scene = ComponentCaptureScene(
        name: "worker-conversation",
        summary: "Worker pane conversation for a worker without terminal output",
        defaultSize: CGSize(width: 520, height: 640),
        states: ["busy", "rate-limited", "recovering", "waiting", "stuck", "permission", "input", "denied",
                 "finished", "failed", "cancelled", "load-failed", "load-failed-then-push", "connection-lost",
                 "short-retry", "queued-at-run-end"]
    ) { context in
        let fixture = Fixture(state: context.state ?? "busy")
        let store = WorkerConversationStore()
        let runId = "capture"
        store.transport = WorkerConversationTransport(requestPage: { [weak store] _, _ in
            let requestId = UUID().uuidString
            DispatchQueue.main.async {
                guard let model = store?.model(runId: runId) else { return }
                model.receivePage(fixture.snapshot, requestId: requestId)
                if let push = fixture.push { model.receiveUpdate(push) }
                if fixture.losesConnection { model.connectionLost() }
                if let message = fixture.queuedMessage {
                    model.draft = message
                    model.sendDraft()
                    model.receiveProbe(.queued, requestId: "send")
                }
            }
            return requestId
        }, send: { _, _ in "send" })
        return AnyView(
            WorkerConversationPane(store: store, runId: runId, live: fixture.live.map(WorkerSlotLiveSlice.init))
                .environment(\.coordinatorChatDetailsStartExpanded, context.state == "denied")
                .frame(width: context.size.width, height: context.size.height)
        )
    }

    private struct Fixture {
        let snapshot: WorkerConversationSnapshot
        let live: WorkerLiveState?
        /// Delivered after the page.
        var push: WorkerConversationSnapshot?
        /// Sent after the page, and answered "queued".
        var queuedMessage: String?
        /// The engine connection drops after the page.
        var losesConnection = false

        init(state: String) {
            var items = [
                Self.message("brief", 1, .engine, "Fix the flaky retry test\n\nMake `retries_after_timeout` deterministic."),
                Self.message("plan", 2, .coordinator, "I'll read the test first, then **replace the sleep** with a fake clock."),
                Self.tool("read", 3, "src/retry_test.rs", .read, output: "fn retries_after_timeout() { sleep(50ms) … }"),
            ]
            var connection = CoordinatorChatConnectionState.initial
            var activity: WorkerActivity = .working
            var waitReason: String?
            var hungSince: String?
            var phase = CoordinatorChatConnectionPhase.working
            var apiRetry: CoordinatorChatApiRetry?
            var runStatus = "running"
            var isReleased = false
            var recoveryReason: String?

            switch state {
            case "busy":
                items.append(Self.item("agent", 4, .agent(CoordinatorChatAgentItem(
                    sessionId: "sub", name: "Find other timing tests", status: .running,
                    parentSessionId: nil, endedTsMs: nil, latestActivity: "Searching src/", launchMode: .foreground
                ))))
                items.append(Self.tool("test", 5, "bazel test //src:retry_test", .execute, status: .inProgress))
            case "rate-limited":
                apiRetry = CoordinatorChatApiRetry(
                    attempt: 3, maxRetries: 8, retryDelayMs: 40_000,
                    message: "Rate limited by the model provider"
                )
            case "short-retry":
                apiRetry = CoordinatorChatApiRetry(
                    attempt: 1, maxRetries: 8, retryDelayMs: 2_000,
                    message: "Rate limited by the model provider"
                )
            case "queued-at-run-end":
                queuedMessage = "Also update the docs for the retry helper."
                phase = .idle
                runStatus = "completed"
                isReleased = true
            case "load-failed-then-push":
                push = WorkerConversationSnapshot(items: [
                    Self.message("pushed", 6, .engine, "Please also check the timeout path."),
                ])
            case "waiting":
                activity = .waitingOnWork
                waitReason = "the retry test run"
                phase = .idle
            case "recovering":
                recoveryReason = "Recovering from an API error (attempt 2 of 5)"
                activity = .idle
                phase = .idle
            case "permission":
                phase = .waitingForPermission
            case "input":
                activity = .waitingForInput
                phase = .idle
            case "failed":
                phase = .failed(reason: "The model provider denied access to the model.")
                runStatus = "failed"
                isReleased = true
            case "cancelled":
                phase = .idle
                runStatus = "cancelled"
                isReleased = true
            case "connection-lost":
                losesConnection = true
            case "stuck":
                hungSince = FriendlyDate.rfc3339(Date().addingTimeInterval(-12 * 60))
            case "denied":
                items.append(Self.tool(
                    "push", 4, "jj git push --branch main", .execute, status: .failed,
                    output: "Boss PreToolUse guard denied: push through the pull request tool instead.",
                    nonExecutionKind: "permission-rule"
                ))
                items.append(Self.message("after", 5, .coordinator, "That push is not allowed. I'll open a pull request."))
            case "finished":
                items.append(Self.tool("test", 4, "bazel test //src:retry_test", .execute, output: "PASSED 100/100"))
                items.append(Self.message("done", 5, .coordinator, "The test is deterministic now. Opened the pull request."))
                phase = .idle
                runStatus = "completed"
                isReleased = true
            default:
                break
            }

            connection = CoordinatorChatConnectionState(
                authState: connection.authState, cancelRequested: false, lastSeq: 5, phase: phase,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: "opencode", agentVersion: nil, mode: nil, model: nil,
                sessionId: "capture", usage: nil, apiRetry: apiRetry
            )
            snapshot = state.hasPrefix("load-failed")
                ? WorkerConversationSnapshot(unavailable: "No conversation was recorded for this run.")
                : WorkerConversationSnapshot(items: items, state: connection, runStatus: runStatus)
            live = isReleased ? nil : WorkerLiveState(
                slotId: 1, runId: "capture", model: "claude-opus-5-6", shellPid: 0,
                lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil, activity: activity,
                liveStatus: nil, liveStatusAt: nil, recoveryStatus: recoveryReason, tmuxHosted: true,
                waitReason: waitReason, hungSince: hungSince, conversationFeed: true
            )
        }

        private static func item(_ id: String, _ seq: UInt64, _ kind: CoordinatorChatItemKind) -> CoordinatorChatItem {
            // Stamped moments ago, so elapsed times read like a live run.
            let tsMs = UInt64(Date().timeIntervalSince1970 * 1000) - 90_000
            return CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: tsMs, kind: kind)
        }

        private static func message(
            _ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String
        ) -> CoordinatorChatItem {
            item(id, seq, .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            )))
        }

        private static func tool(
            _ id: String, _ seq: UInt64, _ title: String, _ kind: CoordinatorChatToolKind,
            status: CoordinatorChatToolStatus = .completed, output: String? = nil, nonExecutionKind: String? = nil
        ) -> CoordinatorChatItem {
            item(id, seq, .toolCall(CoordinatorChatToolCallItem(
                toolCallId: id, blockedByAutoMode: false, status: status, title: title, toolKind: kind,
                input: nil, nonExecutionKind: nonExecutionKind, output: output, parentToolCallId: nil, toolName: nil
            )))
        }
    }
}
