import Foundation
import XCTest
@testable import Boss

final class CoordinatorChatSendStateTests: XCTestCase {
    /// What the model asked the engine to do.
    @MainActor
    private final class Wire {
        var sends: [(text: String, clientMessageId: String, attachments: [CoordinatorChatSendAttachment], requestId: String)] = []
        var cancels: [String] = []
        var fetches: [UInt64] = []
        var failSends = false
        var failCancel = false
    }

    @MainActor
    private func makeLiveModel(phase: CoordinatorChatConnectionPhase = .idle) -> (CoordinatorChatModel, Wire) {
        let model = CoordinatorChatModel()
        let wire = Wire()
        var counter = 0
        model.fetch = { afterSeq in
            wire.fetches.append(afterSeq)
            return "fetch-\(wire.fetches.count)"
        }
        model.sendMessage = { text, id, attachments, _ in
            if wire.failSends { return nil }
            counter += 1
            let requestId = "send-\(counter)"
            wire.sends.append((text, id, attachments, requestId))
            return requestId
        }
        model.cancelTurn = {
            if wire.failCancel { return nil }
            let requestId = "cancel-\(wire.cancels.count + 1)"
            wire.cancels.append(requestId)
            return requestId
        }
        var idCounter = 0
        model.makeClientMessageId = {
            idCounter += 1
            return "client-\(idCounter)"
        }
        model.appSessionRegistered()
        model.coordinatorAttached(backend: .chat)
        model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .state(makeState(phase: phase))))
        return (model, wire)
    }

    private func makeState(
        phase: CoordinatorChatConnectionPhase,
        cancelRequested: Bool = false
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: cancelRequested,
            lastSeq: 1,
            phase: phase,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: nil,
            agentVersion: nil,
            mode: nil,
            model: nil,
            sessionId: nil,
            usage: nil
        )
    }

    private func operatorItem(seq: UInt64, text: String, clientMessageId: String?) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: "msg-\(seq)",
            seq: seq,
            updatedSeq: seq,
            tsMs: 1_795_000_000_000 + seq,
            kind: .message(CoordinatorChatMessageItem(
                role: .operator,
                text: text,
                clientMessageId: clientMessageId,
                messageId: nil,
                sender: nil
            ))
        )
    }

    // MARK: - Pending, queued, delivered

    @MainActor
    func testSentMessageIsPendingThenQueuedThenDeliveredByEngineEcho() {
        let (model, wire) = makeLiveModel(phase: .working)

        model.draft = "check on the review"
        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(model.draft, "")
        XCTAssertEqual(wire.sends.map(\.text), ["check on the review"])
        XCTAssertEqual(model.outgoing.map(\.status), [.pending])
        XCTAssertEqual(model.outgoing.first?.text, "check on the review")

        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])
        XCTAssertEqual(model.statusSummary.queuedLabel, "1 queued")

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(operatorItem(seq: 5, text: "check on the review", clientMessageId: "client-1"))
        ))
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertNil(model.statusSummary.queuedLabel)
    }

    @MainActor
    func testEchoBeforeAcknowledgementStillClearsTheMessage() {
        let (model, _) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(operatorItem(seq: 3, text: "hello", clientMessageId: "client-1"))
        ))
        XCTAssertTrue(model.outgoing.isEmpty)

        // The acknowledgement arriving late must not resurrect it.
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    @MainActor
    func testFetchSnapshotDeliversMessagesSentBeforeAReconnect() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "before the drop"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])

        model.connectionLost()
        model.appSessionRegistered()
        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [operatorItem(seq: 4, text: "before the drop", clientMessageId: "client-1")],
                lastSeq: 4,
                state: makeState(phase: .working),
                inProgress: nil
            )),
            requestId: fetchRequest
        )
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    @MainActor
    func testSendAnswerIsNotDroppedWhileAFetchIsOutstanding() {
        let (model, wire) = makeLiveModel()
        // An unanswered fetch is outstanding after registration.
        XCTAssertFalse(wire.fetches.isEmpty)
        XCTAssertTrue(model.send(text: "hello"))

        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])
    }

    @MainActor
    func testSlashTextIsSentUnchanged() {
        let (model, wire) = makeLiveModel()
        model.draft = "/compact keep the project notes\nsecond line"
        XCTAssertTrue(model.submitDraft())
        XCTAssertEqual(wire.sends.first?.text, "/compact keep the project notes\nsecond line")
    }

    // MARK: - Refusals

    @MainActor
    func testSendRefusedWithoutLiveBackendKeepsTheDraft() {
        let model = CoordinatorChatModel()
        var sendCount = 0
        model.sendMessage = { _, _, _, _ in
            sendCount += 1
            return "r"
        }
        model.draft = "hello"
        XCTAssertFalse(model.submitDraft())
        XCTAssertEqual(model.draft, "hello")
        XCTAssertEqual(sendCount, 0)
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    @MainActor
    func testSendRefusedWhenDisconnected() {
        let (model, wire) = makeLiveModel()
        model.connectionLost()
        XCTAssertNotNil(model.sendUnavailableReason)
        model.draft = "hello"
        XCTAssertFalse(model.submitDraft())
        XCTAssertEqual(model.draft, "hello")
        XCTAssertTrue(wire.sends.isEmpty)
    }

    @MainActor
    func testRequestThatCannotBeWrittenLeavesNoTraceAndKeepsTheDraft() {
        let (model, wire) = makeLiveModel()
        wire.failSends = true
        model.draft = "hello"
        XCTAssertFalse(model.submitDraft())
        XCTAssertEqual(model.draft, "hello")
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    // MARK: - Failures

    @MainActor
    func testBackendNotRunningFailsTheMessageInlineAndRetryWaitsForTheBackend() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))

        model.apply(.backendNotRunning(reason: "adapter crashed"), requestId: "send-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.failed(reason: "adapter crashed")])
        XCTAssertNotNil(model.failureReason)

        // The backend is down, so Retry cannot send; the row says why.
        model.retrySend(clientMessageId: "client-1")
        XCTAssertEqual(wire.sends.count, 1)
        XCTAssertEqual(model.outgoing.map(\.status), [.failed(reason: "The coordinator chat is not running.")])
    }

    @MainActor
    func testRetryAfterARequestErrorReusesTheClientId() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))
        XCTAssertTrue(model.handleRequestError("engine busy", requestId: "send-1"))
        XCTAssertEqual(model.outgoing.map(\.status), [.failed(reason: "engine busy")])

        model.retrySend(clientMessageId: "client-1")
        XCTAssertEqual(wire.sends.map(\.clientMessageId), ["client-1", "client-1"])
        XCTAssertEqual(model.outgoing.map(\.status), [.pending])
    }

    @MainActor
    func testRequestErrorFailsTheMessageAndIsClaimed() {
        let (model, _) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))

        XCTAssertTrue(model.handleRequestError("engine busy", requestId: "send-1"))
        XCTAssertEqual(model.outgoing.map(\.status), [.failed(reason: "engine busy")])
        // An error for an unrelated request is not claimed.
        XCTAssertFalse(model.handleRequestError("other", requestId: "unrelated"))
    }

    @MainActor
    func testEditingAFailedMessageMovesItBackIntoTheComposer() {
        let (model, _) = makeLiveModel()
        XCTAssertTrue(model.send(text: "first try"))
        model.apply(.backendNotRunning(reason: "down"), requestId: "send-1")

        model.draft = "typed since"
        model.editFailedSend(clientMessageId: "client-1")
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "first try\n\ntyped since")
    }

    @MainActor
    func testDismissingAFailedMessageDropsIt() {
        let (model, _) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))
        model.apply(.backendNotRunning(reason: "down"), requestId: "send-1")
        model.dismissFailedSend(clientMessageId: "client-1")
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    @MainActor
    func testQueuedMessageCannotBeEditedOrDismissed() {
        let (model, _) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "hello"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        model.editFailedSend(clientMessageId: "client-1")
        model.dismissFailedSend(clientMessageId: "client-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])
    }

    // MARK: - Reconnect and generations

    @MainActor
    func testUnacknowledgedSendIsResentAfterReconnectOnceSameGenerationFetchSettles() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "hello"))
        model.connectionLost()
        XCTAssertEqual(model.outgoing.map(\.status), [.pending])

        model.appSessionRegistered()
        // Automatic resend must wait until the post-reconnect fetch confirms the generation.
        XCTAssertEqual(wire.sends.count, 1)

        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 1,
                state: makeState(phase: .idle),
                inProgress: nil
            )),
            requestId: fetchRequest
        )
        XCTAssertEqual(wire.sends.map(\.clientMessageId), ["client-1", "client-1"])
        XCTAssertEqual(wire.sends.last?.requestId, "send-2")

        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-2")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])
    }

    @MainActor
    func testReconnectWithNewGenerationFailsPendingSendWithoutDuplicateTransmit() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "from gen one"))
        XCTAssertEqual(wire.sends.count, 1)

        model.connectionLost()
        model.appSessionRegistered()
        // Still held while generation is unknown.
        XCTAssertEqual(wire.sends.count, 1)

        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [],
                lastSeq: 1,
                state: makeState(phase: .idle),
                inProgress: nil
            )),
            requestId: fetchRequest
        )
        // Never transmitted into gen-2; failed cleanly so Retry/Edit is safe.
        XCTAssertEqual(wire.sends.count, 1)
        XCTAssertEqual(model.outgoing.count, 1)
        XCTAssertTrue(model.outgoing[0].status.isFailed)
    }

    @MainActor
    func testReconnectWithSameGenerationDoesNotResendAlreadyDeliveredPendingSend() {
        let (model, wire) = makeLiveModel()
        XCTAssertTrue(model.send(text: "delivered during drop"))
        model.connectionLost()
        model.appSessionRegistered()
        XCTAssertEqual(wire.sends.count, 1)

        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [operatorItem(seq: 4, text: "delivered during drop", clientMessageId: "client-1")],
                lastSeq: 4,
                state: makeState(phase: .working),
                inProgress: nil
            )),
            requestId: fetchRequest
        )
        XCTAssertEqual(wire.sends.count, 1)
        XCTAssertTrue(model.outgoing.isEmpty)
    }

    @MainActor
    func testNewGenerationFailsMessagesTheOldOneNeverDelivered() {
        let (model, _) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "hello"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")

        model.apply(CoordinatorChatTopicEvent(generation: "gen-2", update: .state(makeState(phase: .idle))))
        XCTAssertEqual(model.outgoing.count, 1)
        XCTAssertTrue(model.outgoing[0].status.isFailed)
    }

    @MainActor
    func testSwitchingToTerminalFailsUndeliveredMessages() {
        let (model, _) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "hello"))
        model.coordinatorAttached(backend: .terminal)
        XCTAssertTrue(model.outgoing[0].status.isFailed)
    }

    // MARK: - Stop

    @MainActor
    func testStopSendsCancelOnlyWhileATurnIsRunning() {
        let (model, wire) = makeLiveModel(phase: .idle)
        XCTAssertFalse(model.requestStop())
        XCTAssertTrue(wire.cancels.isEmpty)

        model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .state(makeState(phase: .working))))
        XCTAssertTrue(model.requestStop())
        XCTAssertEqual(wire.cancels, ["cancel-1"])
        XCTAssertEqual(model.statusSummary.title, "Stopping…")

        // A second Escape while stopping does nothing.
        XCTAssertFalse(model.requestStop())
        XCTAssertEqual(wire.cancels.count, 1)
    }

    @MainActor
    func testStopWhileWaitingForPermissionSendsCancel() {
        let (model, wire) = makeLiveModel(phase: .waitingForPermission)
        XCTAssertTrue(model.requestStop())
        XCTAssertEqual(wire.cancels.count, 1)
    }

    @MainActor
    func testStopReturnsQueuedMessagesToTheComposerAheadOfTheCurrentDraft() {
        let (model, _) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "queued one"))
        XCTAssertTrue(model.send(text: "queued two"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        model.apply(.sent(clientMessageId: "client-2"), requestId: "send-2")
        XCTAssertEqual(model.statusSummary.queuedLabel, "2 queued")

        model.draft = "typed while waiting"
        XCTAssertTrue(model.requestStop())
        model.apply(
            .cancelled(returnedToComposer: [
                CoordinatorChatReturnedDraft(clientMessageId: "client-1", text: "queued one"),
                CoordinatorChatReturnedDraft(clientMessageId: "client-2", text: "queued two"),
            ]),
            requestId: "cancel-1"
        )

        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "queued one\n\nqueued two\n\ntyped while waiting")
        XCTAssertFalse(model.isStopPending)
    }

    @MainActor
    func testReturnedDraftWithoutClientIdMatchesTheQueuedTextAndEmptyDraftIsReplaced() {
        let (model, _) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "queued one"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")

        XCTAssertTrue(model.requestStop())
        model.apply(
            .cancelled(returnedToComposer: [CoordinatorChatReturnedDraft(clientMessageId: nil, text: "queued one")]),
            requestId: "cancel-1"
        )
        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "queued one")
    }

    @MainActor
    func testStopWithNothingQueuedLeavesTheComposerAlone() {
        let (model, _) = makeLiveModel(phase: .working)
        model.draft = "keep me"
        XCTAssertTrue(model.requestStop())
        model.apply(.cancelled(returnedToComposer: []), requestId: "cancel-1")
        XCTAssertEqual(model.draft, "keep me")
        XCTAssertFalse(model.isStopPending)
    }

    @MainActor
    func testStopFailureShowsInlineAndAllowsRetry() {
        let (model, wire) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.requestStop())
        XCTAssertTrue(model.handleRequestError("engine busy", requestId: "cancel-1"))
        XCTAssertEqual(model.stopErrorMessage, "engine busy")
        XCTAssertFalse(model.isStopPending)

        XCTAssertTrue(model.requestStop())
        XCTAssertNil(model.stopErrorMessage)
        XCTAssertEqual(wire.cancels.count, 2)
    }

    @MainActor
    func testStopThatCannotBeWrittenReportsInline() {
        let (model, wire) = makeLiveModel(phase: .working)
        wire.failCancel = true
        XCTAssertTrue(model.requestStop())
        XCTAssertNotNil(model.stopErrorMessage)
        XCTAssertFalse(model.isStopPending)
    }

    @MainActor
    func testStopWithLostResponseRestoresQueuedMessageOnReconnectWithoutSending() {
        let (model, wire) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "queued before stop"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])

        model.draft = "typed after stop"
        XCTAssertTrue(model.requestStop())
        XCTAssertEqual(wire.cancels, ["cancel-1"])

        // Socket drops after the engine withdrew the queued message but before
        // the cancelled RPC response reaches the app.
        model.connectionLost()
        XCTAssertEqual(model.outgoing.map(\.status), [.queued])

        model.appSessionRegistered()
        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 5,
                state: makeState(phase: .idle, cancelRequested: false),
                inProgress: nil
            )),
            requestId: fetchRequest
        )

        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "queued before stop\n\ntyped after stop")
        XCTAssertEqual(wire.sends.count, 1)
        XCTAssertEqual(wire.cancels.count, 1)
    }

    @MainActor
    func testStopWithLostResponseDoesNotRestoreQueuedMessageIfDeliveredDuringDisconnect() {
        let (model, wire) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "actually delivered"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertTrue(model.requestStop())
        model.connectionLost()

        model.appSessionRegistered()
        let fetchRequest = "fetch-\(wire.fetches.count)"
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [operatorItem(seq: 6, text: "actually delivered", clientMessageId: "client-1")],
                lastSeq: 6,
                state: makeState(phase: .idle),
                inProgress: nil
            )),
            requestId: fetchRequest
        )

        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "")
        XCTAssertEqual(wire.cancels.count, 1)
    }

    @MainActor
    func testStopWithLostResponseRestoresQueuedMessageWhenTurnClosedAndNewTurnStarted() {
        let (model, wire) = makeLiveModel(phase: .working)
        XCTAssertTrue(model.send(text: "withdrawn queued draft"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertTrue(model.requestStop())
        model.connectionLost()

        model.appSessionRegistered()
        let fetchRequest = "fetch-\(wire.fetches.count)"
        let cancelledBoundary = CoordinatorChatItem(
            id: "turn-8",
            seq: 8,
            updatedSeq: 8,
            tsMs: 1_795_000_000_008,
            kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                agentInitiated: false,
                error: nil,
                origin: .human,
                stopReason: "cancelled"
            ))
        )
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [cancelledBoundary],
                lastSeq: 9,
                state: makeState(phase: .working, cancelRequested: false),
                inProgress: nil
            )),
            requestId: fetchRequest
        )

        XCTAssertTrue(model.outgoing.isEmpty)
        XCTAssertEqual(model.draft, "withdrawn queued draft")
        // Must not resend Cancel against the later turn.
        XCTAssertEqual(wire.cancels.count, 1)
    }

    // MARK: - Ledger

    func testLedgerKeepsAFailureWhenALateAcknowledgementArrives() {
        var ledger = CoordinatorChatSendLedger()
        ledger.beginSend(clientMessageId: "a", text: "hi")
        ledger.markFailed(clientMessageId: "a", reason: "nope")
        ledger.markAccepted(clientMessageId: "a")
        XCTAssertEqual(ledger.messages.first?.status, .failed(reason: "nope"))
    }

    func testLedgerPreservesSendOrder() {
        var ledger = CoordinatorChatSendLedger()
        ledger.beginSend(clientMessageId: "a", text: "one")
        ledger.beginSend(clientMessageId: "b", text: "two")
        ledger.beginSend(clientMessageId: "c", text: "three")
        ledger.removeDelivered(clientMessageIds: ["b"])
        XCTAssertEqual(ledger.messages.map(\.text), ["one", "three"])
    }

    // MARK: - Ideas "Send to Coordinator"

    @MainActor
    func testIdeaSendUsesTheChatSendUnchangedWhenTheChatBackendIsLive() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        vm.engine.outboundRecorder = { sent.append($0) }
        var terminalPastes: [String] = []
        vm.sendToCoordinatorHandler = { text in
            terminalPastes.append(text)
            return true
        }

        vm.coordinatorChat.appSessionRegistered()
        vm.coordinatorChat.coordinatorAttached(backend: .chat)
        vm.coordinatorChat.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .state(makeState(phase: .idle))))
        sent.removeAll()

        vm.ideaDraftBody = "/review the project plan"
        XCTAssertTrue(vm.sendIdeaDraftToCoordinator())

        XCTAssertTrue(terminalPastes.isEmpty)
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "coordinator_chat")
        XCTAssertEqual(sent[0]["op"] as? String, "send")
        XCTAssertEqual(sent[0]["text"] as? String, "/review the project plan")
        XCTAssertFalse((sent[0]["client_message_id"] as? String ?? "").isEmpty)
        XCTAssertEqual(vm.navigationMode, .work)
        XCTAssertEqual(vm.coordinatorChat.outgoing.map(\.text), ["/review the project plan"])
    }

    @MainActor
    func testIdeaSendKeepsTheTerminalPathWhenTheChatBackendIsNotLive() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        vm.engine.outboundRecorder = { sent.append($0) }
        var terminalPastes: [String] = []
        vm.sendToCoordinatorHandler = { text in
            terminalPastes.append(text)
            return true
        }

        vm.ideaDraftBody = "/review the project plan"
        XCTAssertTrue(vm.sendIdeaDraftToCoordinator())
        XCTAssertEqual(terminalPastes, [" /review the project plan"])
        XCTAssertTrue(sent.allSatisfy { ($0["op"] as? String) != "send" })
    }

    @MainActor
    func testIdeaSendReportsFailureWhenTheChatBackendCannotTakeIt() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        vm.coordinatorChat.appSessionRegistered()
        vm.coordinatorChat.coordinatorAttached(backend: .chat)
        vm.coordinatorChat.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .state(makeState(phase: .idle))))
        vm.coordinatorChat.connectionLost()

        vm.ideaDraftBody = "an idea"
        XCTAssertFalse(vm.sendIdeaDraftToCoordinator())
        XCTAssertTrue(vm.coordinatorChat.outgoing.isEmpty)
        XCTAssertEqual(vm.ideaSendFailureNote, "Couldn't send: Disconnected from the engine.")
    }

    @MainActor
    func testIdeaSendFailureNoteUsesTerminalWordingWhenChatBackendIsNotActive() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.ideaDraftBody = "an idea"
        XCTAssertFalse(vm.sendIdeaDraftToCoordinator())
        XCTAssertEqual(
            vm.ideaSendFailureNote,
            "Couldn't send: the coordinator pane isn't ready yet. Try again in a moment."
        )
    }

    @MainActor
    func testConfirmedReplacementReturnsQueuedMessagesToComposerAndFailsPendingWithoutResending() {
        let (model, wire) = makeLiveModel(phase: .working)
        // One queued-but-unsent message and one ambiguous pending send plus a live composer draft.
        XCTAssertTrue(model.send(text: "queued note"))
        model.apply(.sent(clientMessageId: "client-1"), requestId: "send-1")
        XCTAssertTrue(model.send(text: "ambiguous pending"))
        model.draft = "typed in composer"
        XCTAssertEqual(wire.sends.count, 2)

        model.beginConfirmedReplacement()
        model.apply(CoordinatorChatTopicEvent(generation: "gen-2", update: .state(makeState(phase: .idle))))

        // Queued message returns ahead of the preserved composer draft; pending fails and is never auto-resent.
        XCTAssertEqual(model.draft, "queued note\n\ntyped in composer")
        XCTAssertEqual(model.outgoing.map(\.clientMessageId), ["client-2"])
        XCTAssertTrue(model.outgoing[0].status.isFailed)
        XCTAssertEqual(wire.sends.count, 2)
    }
}
