import AppKit
import SwiftUI

/// The real chat panel while a tool waits and ordinary input is pending or received.
@MainActor
enum CoordinatorChatSteeringComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-steering",
        summary: "Input delivery during an active coordinator tool wait",
        defaultSize: CGSize(width: 680, height: 650),
        states: ["queued", "multiple", "received", "empty", "error"]
    ) { context in
        let model = CoordinatorChatModel()
        func message(_ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0, kind: .message(
                CoordinatorChatMessageItem(role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil)
            ))
        }
        var items = [
            message("original", 1, .operator, "Copy the volume and verify the result."),
            message("progress", 2, .coordinator, "93 GiB copied. Waiting for the comparison to finish."),
            CoordinatorChatItem(id: "comparison", seq: 3, updatedSeq: 3, tsMs: 0, kind: .toolCall(
                CoordinatorChatToolCallItem(
                    toolCallId: "comparison", blockedByAutoMode: false, status: .inProgress,
                    title: "Compare copied files", toolKind: .execute, input: "compare source destination",
                    nonExecutionKind: nil, output: "Comparison is running", parentToolCallId: nil, toolName: "exec_command"
                )
            )),
        ]
        var outgoing: [CoordinatorChatOutgoingMessage] = []
        switch context.state {
        case "queued", "multiple", "error":
            outgoing.append(CoordinatorChatOutgoingMessage(
                clientMessageId: "permissions", text: "What permissions does the destination need?", status: .queued
            ))
            if context.state == "multiple" {
                outgoing.append(CoordinatorChatOutgoingMessage(
                    clientMessageId: "continue", text: "Keep verifying after answering that.", status: .queued
                ))
            }
            if context.state == "error" {
                items.append(CoordinatorChatItem(id: "delivery-error", seq: 4, updatedSeq: 4, tsMs: 0, kind: .notice(
                    CoordinatorChatNoticeItem(
                        noticeKind: .error,
                        text: "Codex could not confirm message delivery. The pending message will not be resent automatically.",
                        postTokens: nil, preTokens: nil, trigger: nil
                    )
                )))
            }
        case "received":
            items.append(message("permissions", 4, .operator, "What permissions does the destination need?"))
            items.append(message("answer", 5, .coordinator, "The destination needs write permission. The comparison is still running."))
        default:
            break
        }
        model.loadFixture(items: items, state: CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 5, phase: .working,
            supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: "codex-acp", agentVersion: nil, mode: "read-only", model: nil,
            sessionId: "capture-steering", usage: nil
        ))
        model.loadSendFixture(draft: "", outgoing: outgoing)
        return AnyView(HostedCoordinatorChatPanel(model: model))
    }
}
