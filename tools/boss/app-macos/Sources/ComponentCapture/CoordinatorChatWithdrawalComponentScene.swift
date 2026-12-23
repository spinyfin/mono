import AppKit
import SwiftUI

/// Real transcript and composer at narrow widths during queued-message withdrawal.
@MainActor
enum CoordinatorChatWithdrawalComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-withdrawal",
        summary: "Withdraw one waiting message without changing the active turn or draft",
        defaultSize: CGSize(width: 380, height: 850),
        states: ["single", "multiple", "pending", "failure", "after-cancellation", "delivered", "delivery-started", "stale-fetch", "reconnect-disabled"]
    ) { context in
        let model = CoordinatorChatModel()
        func message(_ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String) -> CoordinatorChatItem {
            CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0, kind: .message(
                CoordinatorChatMessageItem(role: role, text: text, clientMessageId: id, messageId: nil, sender: nil)
            ))
        }
        var items = [
            message("original", 1, .operator, "Verify the copied files."),
            message("progress", 2, .coordinator, "The comparison is still running."),
        ]
        var outgoing = [CoordinatorChatOutgoingMessage(
            clientMessageId: "first", text: "Check the permissions too.", status: .queued
        )]
        if context.state != "single" {
            outgoing.append(CoordinatorChatOutgoingMessage(
                clientMessageId: "middle", text: "Check the permissions too.", status: .queued
            ))
            outgoing.append(CoordinatorChatOutgoingMessage(
                clientMessageId: "last", text: "Then summarize the result.", status: .queued
            ))
        }
        if context.state == "delivered" {
            items.append(message("first", 3, .operator, outgoing[0].text))
            outgoing = []
        }
        model.loadFixture(items: items, state: CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 3, phase: .working,
            supportsAsyncTasks: true, supportsBackgroundSubagents: true,
            agentName: "claude-acp", agentVersion: nil, mode: "auto", model: nil,
            sessionId: "capture-withdrawal", usage: nil
        ))
        model.loadSendFixture(draft: "Keep this unfinished draft", outgoing: outgoing)
        model.withdrawMessage = { _, _ in "withdrawal-fixture" }
        if ["pending", "failure", "after-cancellation", "delivery-started"].contains(context.state ?? "") {
            model.cancelQueuedMessage(clientMessageId: "middle")
        }
        if context.state == "failure" {
            _ = model.handleRequestError("Connection lost before cancellation was confirmed. Retry to check safely.", requestId: "withdrawal-fixture")
        } else if context.state == "after-cancellation" || context.state == "delivery-started" {
            model.apply(.messageWithdrawal(
                generation: "fixture-gen-1", clientMessageId: "middle",
                status: context.state == "after-cancellation" ? .withdrawn : .alreadyDispatched
            ), requestId: "withdrawal-fixture")
        }
        if context.state == "stale-fetch" || context.state == "reconnect-disabled" {
            model.fetch = { _ in "fetch-fixture" }
            if context.state == "reconnect-disabled" {
                model.cancelQueuedMessage(clientMessageId: "middle")
                model.connectionLost()
            }
            model.appSessionRegistered()
            if context.state == "stale-fetch" {
                model.sendMessage = { _, _, _, _ in "send-fixture" }
                model.makeClientMessageId = { "new-message" }
                _ = model.send(text: "Also verify the destination.")
                model.apply(.sent(clientMessageId: "new-message"), requestId: "send-fixture")
            }
            model.apply(.fetch(CoordinatorChatFetchOutcome(
                generation: "fixture-gen-1", items: items, lastSeq: 3,
                state: model.connectionState, inProgress: nil,
                messageQueue: CoordinatorChatMessageQueue(
                    withdrawalEnabled: context.state != "reconnect-disabled",
                    queuedClientMessageIds: outgoing.map(\.id), withdrawnClientMessageIds: []
                )
            )), requestId: "fetch-fixture")
        }
        return AnyView(HostedCoordinatorChatPanel(model: model))
    }
}
