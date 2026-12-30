import XCTest
@testable import Boss

@MainActor
final class WorkerConversationModelTests: XCTestCase {
    func testPageShapesRowsAndOlderPagesAreAskedFromTheOldestItem() {
        let engine = FakeConversationEngine()
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        XCTAssertEqual(model.loadPhase, .loading)

        model.receivePage(
            WorkerConversationSnapshot(items: [
                message("brief", seq: 1, role: .engine, text: "Fix the bug"),
                message("hello", seq: 2, text: "On it"),
                usage(seq: 3),
            ], runStatus: "running"),
            requestId: engine.lastRequestId
        )
        XCTAssertEqual(model.loadPhase, .loaded)
        XCTAssertEqual(model.rows.map(\.id), ["brief", "hello"])
        XCTAssertEqual(model.rows.map(\.isBrief), [true, false])

        model.receiveUpdate(WorkerConversationSnapshot(items: [message("more", seq: 4, text: "Done")]))
        XCTAssertEqual(model.rows.map(\.id), ["brief", "hello", "more"])
    }

    func testBriefIsNotGuessedWhileOlderHistoryExists() {
        let engine = FakeConversationEngine()
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        model.receivePage(
            WorkerConversationSnapshot(items: [message("b", seq: 10, role: .engine, text: "carry on")], hasOlder: true),
            requestId: engine.lastRequestId
        )
        XCTAssertEqual(model.rows.map(\.isBrief), [false])

        model.loadOlderIfNeeded()
        XCTAssertEqual(engine.pageRequests.last?.beforeSeq, 10)
        model.receivePage(
            WorkerConversationSnapshot(items: [message("a", seq: 1, role: .engine, text: "brief")]),
            requestId: engine.lastRequestId
        )
        XCTAssertEqual(model.rows.map(\.id), ["a", "b"])
        XCTAssertEqual(model.rows.map(\.isBrief), [true, false])
    }

    func testAPushThatOvertakesThePageIsKept() {
        let engine = FakeConversationEngine()
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        model.receiveUpdate(WorkerConversationSnapshot(items: [message("late", seq: 5, text: "pushed")]))
        model.receivePage(
            WorkerConversationSnapshot(items: [message("early", seq: 1, text: "paged")]),
            requestId: engine.lastRequestId
        )
        XCTAssertEqual(model.rows.map(\.id), ["early", "late"])
    }

    func testAResetDiscardsWhatWasHeld() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [message("old", seq: 9, text: "old journal")])
        model.receiveUpdate(WorkerConversationSnapshot(items: [message("new", seq: 1, text: "fresh")], reset: true))
        XCTAssertEqual(model.rows.map(\.id), ["new"])
    }

    func testUnavailableAndUnansweredLoadsFailAndCanBeRetried() {
        let engine = FakeConversationEngine()
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        model.receivePage(
            WorkerConversationSnapshot(unavailable: "No journal was recorded."), requestId: engine.lastRequestId
        )
        XCTAssertEqual(model.loadPhase, .failed(reason: "No journal was recorded."))

        model.load()
        XCTAssertEqual(model.loadPhase, .loading)
        model.loadTimedOut(engine.lastRequestId)
        XCTAssertEqual(model.loadPhase, .failed(reason: "The engine did not answer."))

        engine.connected = false
        model.load()
        XCTAssertEqual(model.loadPhase, .failed(reason: "Not connected to the engine."))
    }

    func testAPushAfterAFailedFirstPageKeepsTheFailureAndGuessesNoBrief() {
        let engine = FakeConversationEngine()
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        XCTAssertTrue(model.handleRequestError("boom", requestId: engine.lastRequestId))

        model.receiveUpdate(WorkerConversationSnapshot(items: [message("m", seq: 7, role: .engine, text: "carry on")]))
        XCTAssertEqual(model.loadPhase, .failed(reason: "boom"))
        XCTAssertEqual(model.rows.map(\.isBrief), [false])
    }

    func testAMessageStillQueuedWhenTheRunEndsIsGivenBack() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [])
        model.draft = "also update the docs"
        model.sendDraft()
        model.receiveProbe(.queued, requestId: engine.lastRequestId)

        model.queuedMessageStranded()
        XCTAssertEqual(model.draft, "also update the docs")
        guard case .failed = model.sendStatus else { return XCTFail("expected not sent, got \(model.sendStatus)") }

        // The final conversation shows the worker got it after all.
        model.receiveUpdate(WorkerConversationSnapshot(items: [
            message("echo", seq: 3, role: .engine, text: "also update the docs"),
        ]))
        XCTAssertEqual(model.sendStatus, .idle)
        XCTAssertEqual(model.draft, "")
    }

    func testARefusedOrUnsendableMessageStaysInTheComposer() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [])
        model.draft = "  please stop  "
        model.sendDraft()
        XCTAssertEqual(engine.sent, ["please stop"])
        XCTAssertEqual(model.draft, "")
        XCTAssertEqual(model.sendStatus, .sending)

        model.receiveProbe(.refused(reason: "worker is gone"), requestId: engine.lastRequestId)
        XCTAssertEqual(model.sendStatus, .failed(reason: "worker is gone"))
        XCTAssertEqual(model.draft, "please stop")

        engine.connected = false
        model.sendDraft()
        XCTAssertEqual(model.draft, "please stop")
        XCTAssertNotEqual(model.sendStatus, .sending)
    }

    func testAQueuedMessageClearsWhenTheConversationShowsIt() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [])
        model.draft = "also update the docs"
        model.sendDraft()
        model.receiveProbe(.queued, requestId: engine.lastRequestId)
        XCTAssertEqual(model.sendStatus, .queued)

        model.receiveUpdate(WorkerConversationSnapshot(items: [
            message("echo", seq: 3, role: .engine, text: "also update the docs"),
        ]))
        XCTAssertEqual(model.sendStatus, .idle)
    }

    func testEngineErrorsReachOnlyTheRequestTheyAnswer() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [])
        model.interrupt()
        XCTAssertEqual(model.interruptStatus, .requested)
        XCTAssertFalse(model.handleRequestError("unrelated", requestId: "someone-else"))
        XCTAssertTrue(model.handleRequestError("no such pane", requestId: engine.lastRequestId))
        XCTAssertEqual(model.interruptStatus, .failed(reason: "no such pane"))
    }

    func testStreamedCallsJoinOneRunAndAFinishedRunFoldsWhatNeverFinished() {
        let engine = FakeConversationEngine()
        let model = loadedModel(engine, items: [shellCall("a", seq: 1), shellCall("b", seq: 2, status: .inProgress)])
        XCTAssertEqual(model.rows.map(\.id), ["a", "b"])
        XCTAssertEqual(model.rows.map { $0.toolRun?.members.count }, [1, nil])

        model.receiveUpdate(WorkerConversationSnapshot(items: [shellCall("b", seq: 2)]))
        XCTAssertEqual(model.rows.map(\.id), ["a"])
        XCTAssertEqual(model.rows.map { $0.toolRun?.members.count }, [2])

        model.receiveUpdate(WorkerConversationSnapshot(items: [shellCall("c", seq: 3, status: .inProgress)]))
        XCTAssertEqual(model.rows.map(\.id), ["a", "c"])
        model.receiveUpdate(WorkerConversationSnapshot(runStatus: "completed"))
        XCTAssertEqual(model.rows.map { $0.toolRun?.members.count }, [3])
    }

    private func loadedModel(
        _ engine: FakeConversationEngine, items: [CoordinatorChatItem]
    ) -> WorkerConversationModel {
        let model = WorkerConversationModel(runId: "run", transport: engine.transport)
        model.load()
        model.receivePage(WorkerConversationSnapshot(items: items), requestId: engine.lastRequestId)
        return model
    }
}

@MainActor
final class WorkerConversationStoreTests: XCTestCase {
    func testTheFirstWatcherSubscribesBeforeAskingAndTheLastUnsubscribes() {
        let engine = FakeConversationEngine()
        let store = WorkerConversationStore()
        store.transport = engine.transport
        let grid = UUID()
        let navigator = UUID()

        store.watch("run", owner: grid)
        store.watch("run", owner: navigator)
        XCTAssertEqual(engine.log, ["subscribe worker_conversation.run", "page run"])

        store.watch(nil, owner: grid)
        XCTAssertEqual(engine.log.count, 2)
        store.watch(nil, owner: navigator)
        XCTAssertEqual(engine.log.last, "unsubscribe worker_conversation.run")
    }

    func testAReconnectReopensOnlyWatchedRuns() {
        let engine = FakeConversationEngine()
        let store = WorkerConversationStore()
        store.transport = engine.transport
        let owner = UUID()
        store.watch("gone", owner: owner)
        store.watch("shown", owner: owner)
        store.connectionLost()
        engine.log = []
        store.connectionRestored()
        XCTAssertEqual(engine.log, ["subscribe worker_conversation.shown", "page shown"])
    }

    func testUnsentInputSurvivesAReconnectAndTheRetentionLimit() {
        let engine = FakeConversationEngine()
        let store = WorkerConversationStore()
        store.transport = engine.transport
        let owner = UUID()
        store.watch("typing", owner: owner)
        store.model(runId: "typing").draft = "half a thought"
        store.watch("sending", owner: owner)
        store.model(runId: "sending").draft = "go"
        store.model(runId: "sending").sendDraft()
        for index in 0...WorkerConversationStore.retainedModelLimit {
            store.watch("other-\(index)", owner: owner)
        }

        store.connectionLost()
        store.connectionRestored()
        XCTAssertEqual(store.model(runId: "typing").draft, "half a thought")
        // The lost send is reported and its text returned.
        XCTAssertEqual(store.model(runId: "sending").draft, "go")
    }

    func testAFinishedRunKeepsItsConversationView() {
        let store = WorkerConversationStore()
        store.note(["run": conversationState(runId: "run")])
        store.note([:])
        XCTAssertTrue(store.isConversationRun("run", live: nil))

        // The engine's live word wins, such as when the feed is switched off.
        store.note(["run": conversationState(runId: "run", conversationFeed: false)])
        XCTAssertFalse(store.isConversationRun("run", live: nil))
    }

    func testAConversationRunNeitherShowsNorAsksForATerminal() {
        let live = conversationState(runId: "run")
        let snapshot = WorkerSlotSnapshot.render(runId: "run", viewer: nil, liveState: live, cachedPersona: nil)
        XCTAssertEqual(snapshot.bodyKind, .conversation)
        let released = WorkerSlotSnapshot.render(
            runId: "run", viewer: nil, liveState: nil, cachedPersona: nil, conversationRun: true
        )
        XCTAssertEqual(released.bodyKind, .conversation)

        let grid = AgentsGridModel(isVisible: true)
        grid.apply(
            states: [live], viewers: [:],
            interactivePoolSize: 16, automationPoolSize: 8, reviewPoolSize: 16
        )
        XCTAssertEqual(grid.viewerlessRunIdsOnSelectedPage, [])
    }
}

@MainActor
final class WorkerConversationStatusTests: XCTestCase {
    func testWaitingAndStuckAreDifferentStates() {
        let waiting = resolve(live: conversationState(
            runId: "run", activity: .waitingOnWork, waitReason: "bazel test"
        ))
        let overdue = resolve(live: conversationState(
            runId: "run", activity: .waitOverdue, waitReason: "bazel test"
        ))
        let hung = resolve(live: conversationState(runId: "run", hungSince: "2026-12-23T10:00:00Z"))
        XCTAssertEqual(waiting?.kind, .waiting)
        XCTAssertEqual(overdue?.kind, .stuck)
        XCTAssertEqual(hung?.kind, .stuck)
    }

    func testARunGoingNormallyHasNoBanner() {
        for activity in [WorkerActivity.spawning, .working, .idle] {
            XCTAssertNil(resolve(live: conversationState(runId: "run", activity: activity)), "\(activity)")
        }
        XCTAssertEqual(
            resolve(live: conversationState(runId: "run", activity: .waitingForInput))?.title,
            "Waiting for input"
        )

        var completed = WorkerConversationStatus.Input()
        completed.runStatus = "completed"
        XCTAssertNil(WorkerConversationStatus.resolve(completed))
        completed.runStatus = "cancelled"
        XCTAssertEqual(WorkerConversationStatus.resolve(completed)?.title, "Cancelled")
    }

    func testALoadFailureIsBanneredOnlyOverAConversation() {
        var input = WorkerConversationStatus.Input()
        input.loadPhase = .failed(reason: "Lost the connection to the engine.")
        XCTAssertEqual(WorkerConversationStatus.resolve(input)?.kind, .unavailable)
        // With nothing to show, the timeline states the failure itself.
        input.hasContent = false
        XCTAssertNil(WorkerConversationStatus.resolve(input))
    }

    func testARateLimitWaitSaysWhy() {
        var input = WorkerConversationStatus.Input()
        input.live = WorkerSlotLiveSlice(conversationState(runId: "run"))
        input.phase = .working
        input.apiRetry = CoordinatorChatApiRetry(
            attempt: 2, maxRetries: 8, retryDelayMs: 30_000, message: "Rate limited by the provider"
        )
        let status = WorkerConversationStatus.resolve(input)
        XCTAssertEqual(status?.kind, .retrying)
        XCTAssertEqual(status?.detail, "Rate limited by the provider · retrying after a 30s delay")

        input.apiRetry = CoordinatorChatApiRetry(
            attempt: 1, maxRetries: 8, retryDelayMs: 2_000, message: "Overloaded"
        )
        XCTAssertEqual(WorkerConversationStatus.resolve(input)?.detail, "Overloaded · retrying shortly")
    }

    func testARunThatIsOverSaysHowItEnded() {
        var input = WorkerConversationStatus.Input()
        input.runStatus = "failed"
        input.phase = .failed(reason: "model access denied")
        let failed = WorkerConversationStatus.resolve(input)
        XCTAssertEqual(failed?.kind, .failed)
        XCTAssertEqual(failed?.detail, "model access denied")
        XCTAssertTrue(WorkerConversationStatus.runIsOver(input))

        // Released by the engine, with no status on the feed yet.
        XCTAssertTrue(WorkerConversationStatus.runIsOver(WorkerConversationStatus.Input()))
        XCTAssertNil(WorkerConversationStatus.resolve(WorkerConversationStatus.Input()))
    }

    private func resolve(live: WorkerLiveState) -> WorkerConversationStatus? {
        var input = WorkerConversationStatus.Input()
        input.live = WorkerSlotLiveSlice(live)
        return WorkerConversationStatus.resolve(input)
    }
}

final class WorkerConversationWireTests: XCTestCase {
    func testParsesAHistoryPageAPushAndTheAnswersToAMessage() throws {
        let client = EngineClient(socketPath: "/tmp/unused-worker-conversation-wire.sock")
        let view: [String: Any] = [
            "items": [[
                "id": "m1", "seq": 1, "updated_seq": 1, "ts_ms": 0,
                "kind": ["type": "message", "role": "coordinator", "text": "hi"],
            ] as [String: Any]],
            "has_older": true,
            "run_status": "running",
        ]
        let page = client.parseWorkerConversationReply(
            type: "worker_conversation", payload: ["run_id": "run", "view": view], requestId: "r1"
        )
        guard case let .page(runId, snapshot, requestId) = page else {
            return XCTFail("expected a page, got \(String(describing: page))")
        }
        XCTAssertEqual(runId, "run")
        XCTAssertEqual(requestId, "r1")
        XCTAssertEqual(snapshot.items.map(\.id), ["m1"])
        XCTAssertTrue(snapshot.hasOlder)
        XCTAssertEqual(snapshot.runStatus, "running")

        let push = client.parseWorkerConversationTopicEvent([
            "type": "worker_conversation", "run_id": "run", "view": ["items": [], "reset": true] as [String: Any],
        ])
        guard case let .update(_, update) = push else { return XCTFail("expected an update") }
        XCTAssertTrue(update.reset)

        XCTAssertEqual(
            client.parseWorkerConversationReply(
                type: "probe_refused", payload: ["run_id": "run", "reason": "busy"], requestId: "r2"
            ),
            .probe(runId: "run", outcome: .refused(reason: "busy"), requestId: "r2")
        )
    }
}

@MainActor
final class FakeConversationEngine {
    var connected = true
    var log: [String] = []
    var pageRequests: [(runId: String, beforeSeq: UInt64?)] = []
    var sent: [String] = []
    private var issued = 0
    var lastRequestId: String { "request-\(issued)" }

    var transport: WorkerConversationTransport {
        WorkerConversationTransport(
            subscribe: { self.log.append("subscribe \($0.joined(separator: " "))") },
            unsubscribe: { self.log.append("unsubscribe \($0.joined(separator: " "))") },
            requestPage: { runId, beforeSeq in
                self.log.append("page \(runId)")
                self.pageRequests.append((runId, beforeSeq))
                return self.issue()
            },
            send: { _, text in
                guard let requestId = self.issue() else { return nil }
                self.sent.append(text)
                return requestId
            },
            interrupt: { _ in self.issue() }
        )
    }

    private func issue() -> String? {
        guard connected else { return nil }
        issued += 1
        return lastRequestId
    }
}

private func message(
    _ id: String, seq: UInt64, role: CoordinatorChatMessageRole = .coordinator, text: String
) -> CoordinatorChatItem {
    CoordinatorChatItem(
        id: id, seq: seq, updatedSeq: seq, tsMs: 0,
        kind: .message(CoordinatorChatMessageItem(
            role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
        ))
    )
}

private func shellCall(
    _ id: String, seq: UInt64, status: CoordinatorChatToolStatus = .completed
) -> CoordinatorChatItem {
    CoordinatorChatItem(
        id: id, seq: seq, updatedSeq: seq, tsMs: 0,
        kind: .toolCall(CoordinatorChatToolCallItem(
            toolCallId: id, blockedByAutoMode: false, status: status, title: "ls", toolKind: .execute,
            input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Bash"
        ))
    )
}

private func usage(seq: UInt64) -> CoordinatorChatItem {
    CoordinatorChatItem(id: "usage-\(seq)", seq: seq, updatedSeq: seq, tsMs: 0, kind: .usage(CoordinatorChatUsage(size: 1, used: 1)))
}

private func conversationState(
    runId: String,
    activity: WorkerActivity = .working,
    waitReason: String? = nil,
    hungSince: String? = nil,
    conversationFeed: Bool = true
) -> WorkerLiveState {
    WorkerLiveState(
        name: "Spock", slotId: 1, runId: runId, model: "claude-opus-5-6", shellPid: 0,
        lastEventAt: nil, currentTool: nil, lastToolEndedAt: nil,
        activity: activity, liveStatus: nil, liveStatusAt: nil, recoveryStatus: nil, tmuxHosted: true,
        waitReason: waitReason, hostId: WorkerLiveState.localHostId, pool: "main",
        hungSince: hungSince, conversationFeed: conversationFeed
    )
}
