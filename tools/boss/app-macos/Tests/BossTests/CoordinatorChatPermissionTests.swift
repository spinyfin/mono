import XCTest
@testable import Boss

final class CoordinatorChatPermissionTests: XCTestCase {
    private let options = [
        CoordinatorChatPermissionOption(optionId: "allow-once", optionKind: .allowOnce, name: "Yes"),
        CoordinatorChatPermissionOption(optionId: "reject-once", optionKind: .rejectOnce, name: "No"),
    ]

    private func makeRequest(
        id: String = "7",
        resolution: CoordinatorChatPermissionResolution = .pending
    ) -> CoordinatorChatPermissionRequestItem {
        CoordinatorChatPermissionRequestItem(
            requestId: id,
            options: options,
            resolution: resolution,
            title: "touch probe.txt",
            toolKind: .execute,
            input: "touch probe.txt",
            toolCallId: "toolu_2"
        )
    }

    private func makeItem(
        _ request: CoordinatorChatPermissionRequestItem,
        seq: UInt64 = 5,
        updatedSeq: UInt64? = nil
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: "perm-\(request.requestId)",
            seq: seq,
            updatedSeq: updatedSeq ?? seq,
            tsMs: 1_795_000_000_000 + seq,
            kind: .permissionRequest(request)
        )
    }

    @MainActor
    private func makeModel(
        _ request: CoordinatorChatPermissionRequestItem
    ) -> (CoordinatorChatModel, SentAnswers) {
        let model = CoordinatorChatModel()
        let sent = SentAnswers()
        model.loadFixture(items: [makeItem(request)])
        model.loadPermissionAnswerFixture([:])
        model.answerPermissionRequest = { requestId, optionId in
            sent.calls.append((requestId, optionId))
            return "req-\(sent.calls.count)"
        }
        return (model, sent)
    }

    @MainActor
    private func makeReconnectModel(
        _ request: CoordinatorChatPermissionRequestItem
    ) -> (CoordinatorChatModel, SentAnswers) {
        let (model, sent) = makeModel(request)
        var fetchCount = 0
        model.fetch = { _ in
            fetchCount += 1
            return "fetch-\(fetchCount)"
        }
        return (model, sent)
    }

    private func makeState(lastSeq: UInt64) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: false,
            lastSeq: lastSeq,
            phase: .idle,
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

    private final class SentAnswers {
        var calls: [(String, String)] = []
    }

    // MARK: - Presentation per outcome

    func testPendingRequestOffersEveryOption() {
        let presentation = CoordinatorChatPermissionPresentation(makeRequest())
        XCTAssertEqual(presentation.phase, .awaitingAnswer)
        XCTAssertTrue(presentation.isPending)
        XCTAssertTrue(presentation.optionsEnabled)
        XCTAssertEqual(presentation.options.map(\.name), ["Yes", "No"])
        XCTAssertEqual(presentation.statusLabel, "needs your answer")
        XCTAssertNil(presentation.outcomeLabel)
        XCTAssertNil(presentation.errorMessage)
    }

    func testPendingRequestStaysPendingButDisabledWhileDisconnected() {
        let presentation = CoordinatorChatPermissionPresentation(makeRequest(), canAnswer: false)
        XCTAssertTrue(presentation.isPending)
        XCTAssertFalse(presentation.optionsEnabled)
    }

    func testSendingAnswerDisablesOptionsAndMarksTheChosenOne() {
        let presentation = CoordinatorChatPermissionPresentation(
            makeRequest(), answer: .sending(optionId: "allow-once")
        )
        XCTAssertEqual(presentation.phase, .sending(optionId: "allow-once"))
        XCTAssertTrue(presentation.isPending)
        XCTAssertFalse(presentation.optionsEnabled)
        XCTAssertEqual(presentation.chosenOptionId, "allow-once")
        XCTAssertEqual(presentation.statusLabel, "sending…")
    }

    func testFailedAnswerShowsAnInlineErrorAndOffersTheOptionsAgain() {
        let presentation = CoordinatorChatPermissionPresentation(
            makeRequest(),
            answer: .failed(optionId: "allow-once", reason: "The coordinator chat is not running.")
        )
        XCTAssertEqual(presentation.phase, .awaitingAnswer)
        XCTAssertEqual(presentation.errorMessage, "The coordinator chat is not running.")
        XCTAssertTrue(presentation.optionsEnabled)
    }

    func testSelectedOptionShowsItsNameAndNoButtons() {
        let allowed = CoordinatorChatPermissionPresentation(
            makeRequest(resolution: .selected(optionId: "allow-once", optionName: "Yes"))
        )
        XCTAssertEqual(allowed.outcomeLabel, "Answered: Yes")
        XCTAssertEqual(allowed.tone, .success)
        XCTAssertFalse(allowed.isPending)
        XCTAssertFalse(allowed.optionsEnabled)

        let rejected = CoordinatorChatPermissionPresentation(
            makeRequest(resolution: .selected(optionId: "reject-once", optionName: "No"))
        )
        XCTAssertEqual(rejected.outcomeLabel, "Answered: No")
        XCTAssertEqual(rejected.tone, .neutral)
    }

    func testSelectedOptionFallsBackToItsIdWhenTheNameIsMissing() {
        let presentation = CoordinatorChatPermissionPresentation(
            makeRequest(resolution: .selected(optionId: "allow-always", optionName: nil))
        )
        XCTAssertEqual(presentation.outcomeLabel, "Answered: allow-always")
    }

    func testWithdrawnAndCancelledWithTurnAreTold() {
        let withdrawn = CoordinatorChatPermissionPresentation(makeRequest(resolution: .cancelled(withdrawn: true)))
        XCTAssertEqual(withdrawn.outcomeLabel, "Withdrawn by the agent")
        XCTAssertEqual(withdrawn.statusLabel, "withdrawn")
        XCTAssertFalse(withdrawn.isPending)
        XCTAssertFalse(withdrawn.optionsEnabled)

        let cancelled = CoordinatorChatPermissionPresentation(makeRequest(resolution: .cancelled(withdrawn: false)))
        XCTAssertEqual(cancelled.outcomeLabel, "Cancelled with the turn")
        XCTAssertEqual(cancelled.statusLabel, "cancelled")
        XCTAssertFalse(cancelled.optionsEnabled)
    }

    func testAnswerStateIsIgnoredOnceTheRequestIsResolved() {
        let presentation = CoordinatorChatPermissionPresentation(
            makeRequest(resolution: .cancelled(withdrawn: true)),
            answer: .sending(optionId: "allow-once")
        )
        XCTAssertEqual(presentation.phase, .cancelled(withdrawn: true))
    }

    func testUnknownResolutionIsNotPendingAndHasNoButtons() {
        let presentation = CoordinatorChatPermissionPresentation(makeRequest(resolution: .unknown))
        XCTAssertFalse(presentation.isPending)
        XCTAssertFalse(presentation.optionsEnabled)
    }

    func testInputIsBoundedAndSplitFromItsMarker() {
        let request = CoordinatorChatPermissionRequestItem(
            requestId: "1", options: options, resolution: .pending, title: "cmd",
            toolKind: .execute, input: "cmd\n… truncated: 3 of 90 characters shown", toolCallId: nil
        )
        let presentation = CoordinatorChatPermissionPresentation(request)
        XCTAssertEqual(presentation.input?.body, "cmd")
        XCTAssertEqual(presentation.input?.truncationNote, "truncated: 3 of 90 characters shown")
    }

    // MARK: - Model: answering

    @MainActor
    func testAnsweringSendsTheOptionAndShowsSending() {
        let (model, sent) = makeModel(makeRequest())
        XCTAssertTrue(model.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertEqual(sent.calls.map { "\($0.0)/\($0.1)" }, ["7/allow-once"])
        XCTAssertEqual(model.permissionAnswers["7"], .sending(optionId: "allow-once"))
        // A second tap while the first is in flight is ignored.
        XCTAssertFalse(model.answerPermission(requestId: "7", optionId: "reject-once"))
        XCTAssertEqual(sent.calls.count, 1)
    }

    @MainActor
    func testAcknowledgementKeepsSendingUntilTheResolvedItemArrives() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        model.apply(.permissionAnswered(requestId: "7"), requestId: "req-1")
        XCTAssertEqual(model.permissionAnswers["7"], .sending(optionId: "allow-once"))

        let resolved = makeRequest(resolution: .selected(optionId: "allow-once", optionName: "Yes"))
        model.apply(CoordinatorChatTopicEvent(
            generation: "fixture-gen-1",
            update: .item(makeItem(resolved, updatedSeq: 9))
        ))
        XCTAssertTrue(model.permissionAnswers.isEmpty)
        XCTAssertEqual(
            CoordinatorChatPermissionPresentation(resolved).outcomeLabel,
            "Answered: Yes"
        )
    }

    @MainActor
    func testWithdrawalWhileAnswerIsInFlightShowsWithdrawn() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        let withdrawn = makeRequest(resolution: .cancelled(withdrawn: true))
        model.apply(CoordinatorChatTopicEvent(
            generation: "fixture-gen-1",
            update: .item(makeItem(withdrawn, updatedSeq: 9))
        ))
        XCTAssertTrue(model.permissionAnswers.isEmpty)
        guard case let .permissionRequest(shown)? = model.items.first?.kind else {
            return XCTFail("expected a permission request")
        }
        XCTAssertEqual(shown.resolution, .cancelled(withdrawn: true))
    }

    @MainActor
    func testEngineErrorLeavesTheRequestPendingWithAnInlineError() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        XCTAssertTrue(model.handleRequestError("engine busy", requestId: "req-1"))
        guard case let .failed(optionId, reason)? = model.permissionAnswers["7"] else {
            return XCTFail("expected a failed answer")
        }
        XCTAssertEqual(optionId, "allow-once")
        XCTAssertFalse(reason.isEmpty)
        // A failed answer stays pending and can be retried without dismissing.
        XCTAssertTrue(model.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertEqual(model.permissionAnswers["7"], .sending(optionId: "allow-once"))
    }

    @MainActor
    func testBackendNotRunningFailsTheAnswer() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        model.apply(.backendNotRunning(reason: "The coordinator chat is not running."), requestId: "req-1")
        guard case .failed? = model.permissionAnswers["7"] else {
            return XCTFail("expected a failed answer")
        }
    }

    @MainActor
    func testUnsendableAnswerIsReportedInlineNotDropped() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermissionRequest = { _, _ in nil }
        XCTAssertFalse(model.answerPermission(requestId: "7", optionId: "allow-once"))
        guard case .failed? = model.permissionAnswers["7"] else {
            return XCTFail("expected a failed answer")
        }
    }

    @MainActor
    func testOnlyListedOptionsOfAPendingRequestCanBeAnswered() {
        let resolved = makeRequest(resolution: .cancelled(withdrawn: false))
        let (resolvedModel, resolvedSent) = makeModel(resolved)
        XCTAssertFalse(resolvedModel.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertTrue(resolvedSent.calls.isEmpty)

        let (model, sent) = makeModel(makeRequest())
        XCTAssertFalse(model.answerPermission(requestId: "7", optionId: "not-an-option"))
        XCTAssertFalse(model.answerPermission(requestId: "missing", optionId: "allow-once"))
        XCTAssertTrue(sent.calls.isEmpty)
    }

    @MainActor
    func testConnectionLossForgetsAnswersInFlight() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        model.connectionLost()
        XCTAssertNil(model.permissionAnswers["7"])
        XCTAssertFalse(model.canAnswerPermission)
        // The request is still pending on reconnect, so it renders as pending.
        let presentation = CoordinatorChatPermissionPresentation(makeRequest(), canAnswer: model.canAnswerPermission)
        XCTAssertTrue(presentation.isPending)
        XCTAssertFalse(presentation.optionsEnabled)
    }

    @MainActor
    func testConnectionLossKeepsAnswersTheEngineAlreadyAcknowledged() {
        let (model, _) = makeModel(makeRequest())
        XCTAssertTrue(model.answerPermission(requestId: "7", optionId: "allow-once"))
        model.apply(.permissionAnswered(requestId: "7"), requestId: "req-1")
        model.connectionLost()
        XCTAssertEqual(model.permissionAnswers["7"], .sending(optionId: "allow-once"))
        XCTAssertFalse(model.canAnswerPermission)
    }

    @MainActor
    func testPermissionAnswerIsBlockedUntilPostReconnectFetchCompletes() {
        let (model, sent) = makeReconnectModel(makeRequest())
        model.connectionLost()
        model.appSessionRegistered()
        XCTAssertFalse(model.canAnswerPermission)
        XCTAssertFalse(model.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertTrue(sent.calls.isEmpty)

        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "fixture-gen-1",
                items: [makeItem(makeRequest())],
                lastSeq: 5,
                state: makeState(lastSeq: 5),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        XCTAssertTrue(model.canAnswerPermission)
        XCTAssertTrue(model.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertEqual(sent.calls.map { "\($0.0)/\($0.1)" }, ["7/allow-once"])
    }

    @MainActor
    func testPostReconnectGenerationChangeDiscardsStalePermissionRequest() {
        let (model, sent) = makeReconnectModel(makeRequest())
        model.connectionLost()
        model.appSessionRegistered()
        XCTAssertFalse(model.canAnswerPermission)

        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "fixture-gen-2",
                items: [],
                lastSeq: 0,
                state: makeState(lastSeq: 0),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        XCTAssertTrue(model.items.isEmpty, "old-generation pending request must be discarded")
        XCTAssertFalse(model.canAnswerPermission, "follow-up full fetch must still block answers")
        XCTAssertFalse(model.answerPermission(requestId: "7", optionId: "allow-once"))
        XCTAssertTrue(sent.calls.isEmpty)

        let newRequest = makeRequest(id: "8")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "fixture-gen-2",
                items: [makeItem(newRequest, seq: 1)],
                lastSeq: 1,
                state: makeState(lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-2"
        )
        XCTAssertFalse(model.items.contains { item in
            if case let .permissionRequest(request) = item.kind { return request.requestId == "7" }
            return false
        })
        XCTAssertTrue(model.canAnswerPermission)
        XCTAssertTrue(model.answerPermission(requestId: "8", optionId: "allow-once"))
        XCTAssertEqual(sent.calls.map { "\($0.0)/\($0.1)" }, ["8/allow-once"])
    }

    @MainActor
    func testRequestAlreadyPendingWhenTheAppConnectedRendersAsPending() {
        let (model, _) = makeModel(makeRequest())
        guard case let .permissionRequest(request)? = model.items.first?.kind else {
            return XCTFail("expected a permission request")
        }
        let presentation = CoordinatorChatPermissionPresentation(
            request, answer: model.permissionAnswers[request.requestId], canAnswer: model.canAnswerPermission
        )
        XCTAssertEqual(presentation.phase, .awaitingAnswer)
        XCTAssertTrue(presentation.optionsEnabled)
    }

    @MainActor
    func testNewGenerationClearsAnswerState() {
        let (model, _) = makeModel(makeRequest())
        model.answerPermission(requestId: "7", optionId: "allow-once")
        model.apply(CoordinatorChatTopicEvent(
            generation: "fixture-gen-2",
            update: .state(CoordinatorChatConnectionState(
                authState: .authenticated, cancelRequested: false, lastSeq: 0, phase: .idle,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true, agentName: nil,
                agentVersion: nil, mode: nil, model: nil, sessionId: nil, usage: nil
            ))
        ))
        XCTAssertTrue(model.permissionAnswers.isEmpty)
    }

    // MARK: - Fixture

    @MainActor
    func testActivityFixtureCoversEveryToolStatusAndPermissionOutcome() {
        let items = BossCoordinatorChatActivityFixtures.items()
        var statuses = Set<String>()
        var outcomes = Set<String>()
        var notRun = false
        var truncated = false
        for item in items {
            switch item.kind {
            case let .toolCall(tool):
                let presentation = CoordinatorChatToolPresentation(tool)
                statuses.insert(presentation.statusLabel)
                notRun = notRun || presentation.notRunLabel != nil
                truncated = truncated || presentation.output?.truncationNote != nil
            case let .permissionRequest(request):
                outcomes.insert(CoordinatorChatPermissionPresentation(request).statusLabel)
            default:
                break
            }
        }
        XCTAssertEqual(statuses, ["pending", "running", "completed", "failed", "not run"])
        XCTAssertEqual(outcomes, ["needs your answer", "answered", "withdrawn", "cancelled"])
        XCTAssertTrue(notRun)
        XCTAssertTrue(truncated)
    }
}
