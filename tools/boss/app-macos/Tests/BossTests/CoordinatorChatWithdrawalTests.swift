import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatWithdrawalTests: XCTestCase {
    func testCancelIsAnAccessibleButtonAtNarrowWidths() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            var message = CoordinatorChatOutgoingMessage(clientMessageId: "one", text: "Waiting message", status: .queued)
            message.cancellationAllowed = true
            var pressed = false
            let row = CoordinatorChatOutgoingRow(message: message, onRetry: {}, onEdit: {}, onDismiss: {}, onCancel: { pressed = true })
            let host = NSHostingView(rootView: row)
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 280, height: 240), styleMask: [.borderless], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.contentView = nil; window.close() }
            host.frame = NSRect(x: 0, y: 0, width: 280, height: 240)
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.1))
            let button = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-chat-outgoing-cancel-one", in: host))
            XCTAssertEqual(AccessibilityTestHelpers.role(of: button), NSAccessibility.Role.button.rawValue)
            XCTAssertEqual(AccessibilityTestHelpers.label(of: button), "Cancel queued message")
            XCTAssertTrue(AccessibilityTestHelpers.isEnabled(button))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(button))
            XCTAssertTrue(pressed)
        }
    }

    private func model(clock: RefetchClock = .continuous) -> CoordinatorChatModel {
        let model = CoordinatorChatModel(clock: clock)
        model.loadFixture(generation: "generation", items: [])
        model.loadSendFixture(draft: "Unfinished draft", draftAttachments: [attachment("draft")], outgoing: [
            CoordinatorChatOutgoingMessage(clientMessageId: "first", text: "same text", status: .queued, attachments: [attachment("first")]),
            CoordinatorChatOutgoingMessage(clientMessageId: "middle", text: "same text", status: .queued),
            CoordinatorChatOutgoingMessage(clientMessageId: "last", text: "last message", status: .queued, attachments: [attachment("last")]),
        ])
        return model
    }

    private func attachment(_ id: String) -> CoordinatorChatDraftAttachment {
        CoordinatorChatDraftAttachment(id: id, fileURL: URL(fileURLWithPath: "/tmp/" + id + ".png"), filename: id + ".png", isStaged: false)
    }

    func testMiddleCancellationWaitsForConfirmationAndDoubleClickSendsOnce() {
        let model = model()
        var requests: [String] = []
        model.withdrawMessage = { generation, id in
            XCTAssertEqual(generation, "generation")
            requests.append(id)
            return "withdraw"
        }
        model.cancelTurn = { XCTFail("Individual cancellation must not Stop"); return nil }
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.cancelQueuedMessage(clientMessageId: "middle")
        XCTAssertEqual(requests, ["middle"])
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "middle", "last"])
        XCTAssertEqual(model.outgoing[1].withdrawal, .pending)
        XCTAssertEqual(model.draft, "Unfinished draft")
        model.apply(.messageWithdrawal(generation: "wrong", clientMessageId: "middle", status: .withdrawn), requestId: "withdraw")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "middle", "last"])
        model.apply(.messageWithdrawal(generation: "generation", clientMessageId: "middle", status: .withdrawn), requestId: "withdraw")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
        XCTAssertEqual(model.draft, "Unfinished draft")
        XCTAssertEqual(model.draftAttachments, [attachment("draft")])
        XCTAssertEqual(model.outgoing.flatMap(\.attachments), [attachment("first"), attachment("last")])
        model.apply(.sent(clientMessageId: "middle"), requestId: "old-send")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
    }

    func testLostReplyTimesOutIntoReconciliationWithoutHidingTheBubble() async {
        let clock = ManualRefetchClock()
        let model = model(clock: clock.refetchClock)
        clock.timersHeld = { model.outgoing.contains(where: { $0.withdrawal == .pending }) ? 1 : 0 }
        var fetches = 0
        model.fetch = { _ in fetches += 1; return "fetch" }
        model.withdrawMessage = { _, _ in "withdraw" }
        model.cancelQueuedMessage(clientMessageId: "middle")
        await clock.advance(by: .seconds(10))
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "middle", "last"])
        if case .failed = model.outgoing[1].withdrawal {} else { XCTFail("Cancellation must become retryable") }
        XCTAssertEqual(fetches, 1)
    }

    func testAmbiguousErrorKeepsBubbleAndRetryReconcilesByTheSameId() {
        let model = model()
        var calls = 0
        model.withdrawMessage = { _, id in
            XCTAssertEqual(id, "middle")
            calls += 1
            return "withdraw-\(calls)"
        }
        model.cancelQueuedMessage(clientMessageId: "middle")
        XCTAssertTrue(model.handleRequestError("Answer was lost", requestId: "withdraw-1"))
        XCTAssertEqual(model.outgoing[1].status, .queued)
        XCTAssertEqual(model.outgoing[1].withdrawal, .failed("Answer was lost"))
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.apply(.messageWithdrawal(generation: "generation", clientMessageId: "middle", status: .withdrawn), requestId: "withdraw-2")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
        XCTAssertEqual(calls, 2)
    }

    func testDeliveryWinningDoesNotHideTheMessageOrInterruptTheTurn() {
        let model = model()
        model.withdrawMessage = { _, _ in "withdraw" }
        model.cancelTurn = { XCTFail("Delivery winning must not Stop"); return nil }
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.apply(.messageWithdrawal(generation: "generation", clientMessageId: "middle", status: .alreadyDispatched), requestId: "withdraw")
        XCTAssertEqual(model.outgoing[1].withdrawal, .deliveryStarted)
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "middle", "last"])
        let item = CoordinatorChatItem(id: "delivered", seq: 101, updatedSeq: 101, tsMs: 0, kind: .message(
            CoordinatorChatMessageItem(role: .operator, text: "same text", clientMessageId: "middle", messageId: nil, sender: nil)
        ))
        model.apply(CoordinatorChatTopicEvent(generation: "generation", update: .item(item)))
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
        XCTAssertEqual(model.draft, "Unfinished draft")
        XCTAssertFalse(model.connectionState.cancelRequested)
    }

    func testReconnectRetriesOnlyUnresolvedCancellationAfterFetchingDelivery() {
        let model = model()
        var calls: [String] = []
        model.withdrawMessage = { _, id in calls.append(id); return "withdraw-\(calls.count)" }
        model.fetch = { _ in "fetch" }
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.connectionLost()
        XCTAssertEqual(calls, ["middle"])
        model.appSessionRegistered()
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 100,
            state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(withdrawalEnabled: true, queuedClientMessageIds: ["first", "middle", "last"], withdrawnClientMessageIds: [])
        )), requestId: "fetch")
        XCTAssertEqual(calls, ["middle", "middle"])
        model.apply(.messageWithdrawal(generation: "generation", clientMessageId: "middle", status: .withdrawn), requestId: "withdraw-2")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
    }

    func testPendingAndFailedSendsCannotBeCancelled() {
        let model = model()
        model.loadSendFixture(draft: "draft", outgoing: [
            CoordinatorChatOutgoingMessage(clientMessageId: "pending", text: "pending", status: .pending),
            CoordinatorChatOutgoingMessage(clientMessageId: "failed", text: "failed", status: .failed(reason: "rejected")),
        ])
        model.withdrawMessage = { _, _ in XCTFail("Only acknowledged queued messages can be withdrawn"); return nil }
        model.cancelQueuedMessage(clientMessageId: "pending")
        model.cancelQueuedMessage(clientMessageId: "failed")
        XCTAssertEqual(model.outgoing.map(\.id), ["pending", "failed"])
    }

    func testAcceptedMessageOffersCancellationWithoutFetchingAnIntactStream() {
        let model = model()
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 100, state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(
                withdrawalEnabled: true, queuedClientMessageIds: ["first", "middle", "last"], withdrawnClientMessageIds: []
            )
        )), requestId: nil)
        model.fetch = { _ in XCTFail("Acknowledgement must not fetch an intact stream"); return nil }
        model.sendMessage = { _, _, _, _ in "send" }
        model.makeClientMessageId = { "new-message" }
        XCTAssertTrue(model.send(text: "One more message"))
        model.apply(.sent(clientMessageId: "new-message"), requestId: "send")
        let accepted = model.outgoing.first { $0.id == "new-message" }
        XCTAssertEqual(accepted?.status, .queued)
        XCTAssertEqual(accepted?.cancellationAllowed, true)
    }

    func testOlderFetchPreservesNewSendAcknowledgementAndRetryableCancellation() {
        let model = model()
        var fetches = 0
        model.fetch = { _ in fetches += 1; return "fetch-\(fetches)" }
        model.appSessionRegistered()
        model.sendMessage = { _, _, _, _ in "send" }
        model.makeClientMessageId = { "new-message" }
        XCTAssertTrue(model.send(text: "One more message"))
        model.apply(.sent(clientMessageId: "new-message"), requestId: "send")
        model.withdrawMessage = { _, _ in "withdraw" }
        model.cancelQueuedMessage(clientMessageId: "new-message")
        XCTAssertTrue(model.handleRequestError("Answer was lost", requestId: "withdraw"))
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 100, state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(
                withdrawalEnabled: true, queuedClientMessageIds: ["first", "middle", "last"], withdrawnClientMessageIds: []
            )
        )), requestId: "fetch-1")
        let accepted = model.outgoing.first { $0.id == "new-message" }
        XCTAssertEqual(accepted?.status, .queued)
        XCTAssertEqual(accepted?.cancellationAllowed, true)
        XCTAssertEqual(accepted?.withdrawal, .failed("Answer was lost"))
        // A subsequent snapshot is authoritative once this acknowledgement predates the request.
        XCTAssertEqual(fetches, 2)
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 101, state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(
                withdrawalEnabled: true, queuedClientMessageIds: ["first", "middle", "last"], withdrawnClientMessageIds: []
            )
        )), requestId: "fetch-2")
        XCTAssertEqual(model.outgoing.first { $0.id == "new-message" }?.cancellationAllowed, false)
        XCTAssertEqual(model.outgoing.first { $0.id == "new-message" }?.withdrawal, .deliveryStarted)
    }

    func testDisabledWithdrawalAfterReconnectRestoresQueuedFooter() {
        let model = model()
        var calls = 0
        model.withdrawMessage = { _, _ in calls += 1; return "withdraw" }
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.connectionLost()
        XCTAssertEqual(model.outgoing[1].withdrawal, .failed("Checking cancellation after reconnecting…"))
        model.fetch = { _ in "fetch" }
        model.appSessionRegistered()
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 100, state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(
                withdrawalEnabled: false, queuedClientMessageIds: ["first", "middle", "last"], withdrawnClientMessageIds: []
            )
        )), requestId: "fetch")
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "middle", "last"])
        XCTAssertEqual(model.outgoing[1].status, .queued)
        XCTAssertNil(model.outgoing[1].withdrawal)
        XCTAssertTrue(model.outgoing.allSatisfy { !$0.cancellationAllowed })
    }

    func testSnapshotConfirmsLostCancellationAndDisablesNewCancellations() {
        let model = model()
        model.withdrawMessage = { _, _ in "withdraw" }
        model.cancelQueuedMessage(clientMessageId: "middle")
        model.connectionLost()
        model.fetch = { _ in "fetch" }
        model.appSessionRegistered()
        model.apply(.fetch(CoordinatorChatFetchOutcome(
            generation: "generation", items: [], lastSeq: 100, state: model.connectionState, inProgress: nil,
            messageQueue: CoordinatorChatMessageQueue(
                withdrawalEnabled: false, queuedClientMessageIds: ["first", "last"], withdrawnClientMessageIds: ["middle"]
            )
        )), requestId: "fetch")
        XCTAssertEqual(model.outgoing.map(\.id), ["first", "last"])
        XCTAssertTrue(model.outgoing.allSatisfy { !$0.cancellationAllowed })
        XCTAssertEqual(model.draft, "Unfinished draft")
    }

    func testAuthoritativeQueueAllowsRetryAfterDeliveryWasRequeued() {
        var withdrawals = CoordinatorChatMessageWithdrawals()
        withdrawals.enabled = true
        let message = CoordinatorChatOutgoingMessage(clientMessageId: "id", text: "message", status: .queued)
        withdrawals.begin(message: message, generation: "g", send: { _, _ in "request" })
        XCTAssertFalse(withdrawals.apply(generation: "g", id: "id", status: .alreadyDispatched, requestId: "request"))
        withdrawals.applyQueue(CoordinatorChatMessageQueue(
            withdrawalEnabled: true, queuedClientMessageIds: ["id"], withdrawnClientMessageIds: []
        ), generation: "g")
        var retried = false
        withdrawals.begin(message: message, generation: "g", send: { _, _ in retried = true; return "retry" })
        XCTAssertTrue(retried)
        XCTAssertEqual(withdrawals.decorate([message]).first?.withdrawal, .pending)
    }
}
