import Foundation
import XCTest
@testable import Boss

/// Deterministic `RefetchClock` for `CoordinatorChatModel`'s streaming publish
/// timer. Mirrors `ManualRefetchClock` without depending on `ChatViewModel`.
private final class CoordinatorChatTestClock: @unchecked Sendable {
    private struct Sleeper {
        let id: Int
        let deadline: ContinuousClock.Instant
        let continuation: CheckedContinuation<Void, any Error>
    }

    private let lock = NSLock()
    private var instant = ContinuousClock.now
    private var sleepers: [Sleeper] = []
    private var nextId = 0

    var refetchClock: RefetchClock {
        RefetchClock(
            now: { self.now },
            sleep: { try await self.sleep(for: $0) }
        )
    }

    var now: ContinuousClock.Instant {
        lock.withLock { instant }
    }

    var sleepersCount: Int {
        lock.withLock { sleepers.count }
    }

    @MainActor
    func advance(
        by duration: Duration,
        driving model: CoordinatorChatModel,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        let target = now + duration
        await waitUntilAtRest(model: model, file: file, line: line)
        while let sleeper = takeDueSleeper(by: target) {
            sleeper.continuation.resume()
            await waitUntilAtRest(model: model, file: file, line: line)
        }
        lock.withLock { instant = target }
    }

    @MainActor
    private func waitUntilAtRest(model: CoordinatorChatModel, file: StaticString, line: UInt) async {
        let deadline = ContinuousClock.now + .seconds(5)
        while sleepersCount != (model.hasPendingStreamingFlushForTesting ? 1 : 0) {
            if ContinuousClock.now >= deadline {
                XCTFail("streaming flush timer did not come to rest", file: file, line: line)
                return
            }
            await Task.yield()
        }
    }

    private func takeDueSleeper(by target: ContinuousClock.Instant) -> Sleeper? {
        lock.withLock {
            guard let next = sleepers.min(by: { ($0.deadline, $0.id) < ($1.deadline, $1.id) }),
                  next.deadline <= target
            else { return nil }
            sleepers.removeAll { $0.id == next.id }
            instant = max(instant, next.deadline)
            return next
        }
    }

    @MainActor
    private func sleep(for duration: Duration) async throws {
        guard duration > .zero else { return try Task.checkCancellation() }
        let id = lock.withLock { () -> Int in
            nextId += 1
            return nextId
        }
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, any Error>) in
                let asleep = lock.withLock { () -> Bool in
                    guard !Task.isCancelled else { return false }
                    sleepers.append(Sleeper(id: id, deadline: instant + duration, continuation: continuation))
                    return true
                }
                if !asleep { continuation.resume(throwing: CancellationError()) }
            }
        } onCancel: {
            let cancelled = lock.withLock { () -> Sleeper? in
                guard let idx = sleepers.firstIndex(where: { $0.id == id }) else { return nil }
                return sleepers.remove(at: idx)
            }
            cancelled?.continuation.resume(throwing: CancellationError())
        }
    }
}

final class CoordinatorChatModelTests: XCTestCase {
    private func makeMessageItem(
        id: String,
        seq: UInt64,
        updatedSeq: UInt64? = nil,
        role: CoordinatorChatMessageRole,
        text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: updatedSeq ?? seq,
            tsMs: 1_795_000_000_000 + seq,
            kind: .message(CoordinatorChatMessageItem(
                role: role,
                text: text,
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
    }

    private func makeState(
        phase: CoordinatorChatConnectionPhase = .idle,
        lastSeq: UInt64 = 0,
        authState: CoordinatorChatAuthState = .authenticated
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: authState,
            cancelRequested: false,
            lastSeq: lastSeq,
            phase: phase,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: "claude-agent-acp",
            agentVersion: "0.110.0",
            mode: "auto",
            model: "claude-opus-4-6",
            sessionId: "sess-1",
            usage: nil
        )
    }

    @MainActor
    func testSubscribeFetchBacklogAndTerminalSwitchLifecycle() {
        let model = CoordinatorChatModel()
        var subscribedTopics: [[String]] = []
        var fetchCalls: [UInt64] = []
        var reqCounter = 0

        model.subscribe = { subscribedTopics.append($0) }
        model.fetch = { afterSeq in
            fetchCalls.append(afterSeq)
            reqCounter += 1
            return "fetch-\(reqCounter)"
        }

        XCTAssertFalse(model.shouldShowInWorkPanel)
        model.appSessionRegistered()
        XCTAssertEqual(subscribedTopics, [[CoordinatorChatModel.topic]])
        XCTAssertEqual(fetchCalls, [0])

        // On terminal backend, default "not running" reply keeps the panel hidden.
        model.apply(.backendNotRunning(reason: CoordinatorChatModel.defaultNotRunningReason), requestId: "fetch-1")
        XCTAssertFalse(model.shouldShowInWorkPanel)
        XCTAssertNil(model.failureReason)

        // Attaching chat backend fetches backlog from 0 and shows the panel.
        model.coordinatorAttached(backend: .chat)
        XCTAssertTrue(model.shouldShowInWorkPanel)
        XCTAssertEqual(fetchCalls, [0, 0])

        let brief = makeMessageItem(id: "msg-2", seq: 2, role: .engine, text: "Session brief")
        let reply = makeMessageItem(id: "msg-5", seq: 5, role: .coordinator, text: "Ready.")
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [reply, brief],
                lastSeq: 5,
                state: makeState(phase: .idle, lastSeq: 5),
                inProgress: nil
            )),
            requestId: "fetch-2"
        )
        XCTAssertEqual(model.generation, "gen-1")
        XCTAssertEqual(model.items.map(\.id), ["msg-2", "msg-5"])
        XCTAssertEqual(model.lastSeq, 5)

        // Switching back to terminal hides the chat panel and suppresses any
        // late fetch reply that was in flight before the switch.
        model.handleResyncRequired()
        XCTAssertEqual(fetchCalls, [0, 0, 5])
        model.coordinatorAttached(backend: .terminal)
        XCTAssertFalse(model.shouldShowInWorkPanel)
        XCTAssertFalse(model.isBackendActive)

        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [brief],
                lastSeq: 5,
                state: makeState(phase: .idle, lastSeq: 5),
                inProgress: nil
            )),
            requestId: "fetch-3"
        )
        XCTAssertFalse(model.shouldShowInWorkPanel, "stale fetch after terminal attach must not re-activate chat")
    }

    @MainActor
    func testStatePushBeforeInitialFetchDoesNotSkipBacklog() {
        let model = CoordinatorChatModel()
        var fetchCalls: [UInt64] = []
        var reqCounter = 0
        model.fetch = { afterSeq in
            fetchCalls.append(afterSeq)
            reqCounter += 1
            return "fetch-\(reqCounter)"
        }

        // Engine adopts a generation already at seq 500 and pushes State before
        // the app completes its first fetch.
        model.appSessionRegistered()
        XCTAssertEqual(fetchCalls, [0])

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-adopted",
            update: .state(makeState(phase: .idle, lastSeq: 500))
        ))
        XCTAssertEqual(model.lastSeq, 0, "state push alone must not advance past unfetched backlog")

        // A resync before the initial fetch finishes still asks from 0 once the
        // in-flight fetch clears.
        model.apply(.backendNotRunning(reason: CoordinatorChatModel.defaultNotRunningReason), requestId: "fetch-1")
        model.handleResyncRequired()
        XCTAssertEqual(fetchCalls, [0, 0])
    }

    @MainActor
    func testDeltaApplicationUTF8OffsetsDuplicateOverlapAndGapResync() {
        let clock = CoordinatorChatTestClock()
        let model = CoordinatorChatModel(clock: clock.refetchClock, publishInterval: .zero)
        var fetchCalls: [UInt64] = []
        var reqCounter = 0
        model.fetch = { afterSeq in
            fetchCalls.append(afterSeq)
            reqCounter += 1
            return "fetch-\(reqCounter)"
        }

        model.appSessionRegistered()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessageItem(id: "msg-1", seq: 1, role: .engine, text: "Brief")],
                lastSeq: 1,
                state: makeState(phase: .working, lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        XCTAssertEqual(fetchCalls, [0])

        // Multi-byte UTF-8 ("→" is 3 bytes): "Hi →" = 6 UTF-8 bytes.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 10, offset: 0, text: "Hi →"))
        ))
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Hi →")

        // Duplicate prefix is ignored idempotently without triggering a resync.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 10, offset: 0, text: "Hi"))
        ))
        XCTAssertEqual(fetchCalls, [0])
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Hi →")

        // Contiguous delta at exact UTF-8 byte offset 6 appends cleanly.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 11, offset: 6, text: " ok"))
        ))
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Hi → ok")
        XCTAssertEqual(fetchCalls, [0])

        // Partial overlap starting at offset 6 (" ok!") appends strictly newer suffix "!".
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 12, offset: 6, text: " ok!"))
        ))
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Hi → ok!")
        XCTAssertEqual(fetchCalls, [0])

        // Gap (offset 50 > current 10 UTF-8 bytes) triggers resync from lastFetchedSeq (1).
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 15, offset: 50, text: "late"))
        ))
        XCTAssertEqual(fetchCalls, [0, 1])

        // Snapshot recovers full in_progress text and clears gap.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 15,
                state: makeState(phase: .working, lastSeq: 15),
                inProgress: CoordinatorChatInProgressMessage(
                    itemId: "msg-10",
                    startedSeq: 10,
                    updatedSeq: 15,
                    role: .coordinator,
                    text: "Hi → ok! recovered"
                )
            )),
            requestId: "fetch-2"
        )
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Hi → ok! recovered")

        // Finalizing item replaces streaming display; a late delta for the same
        // item id is ignored instead of spawning a duplicate streaming row.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "msg-10", seq: 10, updatedSeq: 16, role: .coordinator, text: "Hi → ok! recovered"))
        ))
        XCTAssertNil(model.streamingDisplay)
        XCTAssertEqual(model.items.last?.id, "msg-10")

        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 10, offset: 0, text: "Hi →"))
        ))
        XCTAssertNil(model.streamingDisplay)
        XCTAssertEqual(fetchCalls, [0, 1])

        // Non-zero offset when no streaming message is active triggers resync.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-20", seq: 21, offset: 4, text: "mid"))
        ))
        XCTAssertEqual(fetchCalls, [0, 1, 15])
    }

    @MainActor
    func testMisalignedMultiByteOverlapTriggersResync() {
        let clock = CoordinatorChatTestClock()
        let model = CoordinatorChatModel(clock: clock.refetchClock, publishInterval: .zero)
        var fetchCalls: [UInt64] = []
        model.fetch = { afterSeq in
            fetchCalls.append(afterSeq)
            return "fetch-\(fetchCalls.count)"
        }

        model.appSessionRegistered()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 1,
                state: makeState(phase: .working, lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )

        // "a" (1 byte) + "b" (1 byte) = 2 bytes.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-2", seq: 2, offset: 0, text: "ab"))
        ))
        // Delta starting at offset 1 with "→x" ("→" spans bytes 1..4):
        // overlapBytes = 2 - 1 = 1 lands inside the 3-byte UTF-8 sequence for "→".
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-2", seq: 3, offset: 1, text: "→x"))
        ))
        XCTAssertEqual(fetchCalls, [0, 1], "mid-scalar overlap must resync instead of mis-slicing UTF-8")
    }

    @MainActor
    func testStreamingPublishIsRateBoundedAndSplitsSettledBlocksFromTail() async {
        let clock = CoordinatorChatTestClock()
        let model = CoordinatorChatModel(clock: clock.refetchClock, publishInterval: .milliseconds(125))

        // First delta publishes immediately.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 10, offset: 0, text: "First paragraph."))
        ))
        XCTAssertEqual(model.streamingDisplay?.settledBlocks, [])
        XCTAssertEqual(model.streamingDisplay?.activeTail, "First paragraph.")

        // Rapid follow-up deltas within the 125 ms window coalesce into the buffer
        // without republishing until the interval elapses.
        let chunk2 = "\n\nSecond "
        let chunk3 = "paragraph tail"
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 11, offset: 16, text: chunk2))
        ))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "msg-10", seq: 12, offset: 16 + chunk2.utf8.count, text: chunk3))
        ))
        XCTAssertEqual(model.streamingDisplay?.activeTail, "First paragraph.", "display must stay throttled inside 125 ms")

        await clock.advance(by: .milliseconds(100), driving: model)
        XCTAssertEqual(model.streamingDisplay?.activeTail, "First paragraph.")

        await clock.advance(by: .milliseconds(25), driving: model)
        XCTAssertEqual(
            model.streamingDisplay?.settledBlocks,
            [CoordinatorChatStreamingBlock(index: 0, markdown: "First paragraph.")]
        )
        XCTAssertEqual(model.streamingDisplay?.activeTail, "Second paragraph tail")
    }

    func testMarkdownSplitterKeepsFencedCodeBlocksIntactAcrossBlankLines() {
        let text = """
        Intro paragraph.

        ```swift
        let a = 1

        let b = 2
        ```

        - Nested example:
            ```sh
            echo one

            echo two
            ```

        Trailing active paragraph
        """
        let split = CoordinatorChatMarkdownSplitter.split(text)
        XCTAssertEqual(split.settledBlocks.count, 3)
        XCTAssertEqual(split.settledBlocks[0].markdown, "Intro paragraph.")
        XCTAssertEqual(
            split.settledBlocks[1].markdown,
            """
            ```swift
            let a = 1

            let b = 2
            ```
            """
        )
        XCTAssertTrue(split.settledBlocks[2].markdown.contains("echo one\n\n    echo two"))
        XCTAssertEqual(split.activeTail, "Trailing active paragraph")

        // An unclosed fence with an internal blank line stays in activeTail.
        let openFence = "Before.\n\n```rust\nfn main() {\n\n    println!(\"hi\");"
        let openSplit = CoordinatorChatMarkdownSplitter.split(openFence)
        XCTAssertEqual(openSplit.settledBlocks.map(\.markdown), ["Before."])
        XCTAssertEqual(openSplit.activeTail, "```rust\nfn main() {\n\n    println!(\"hi\");")
    }

    @MainActor
    func testPeerTurnLabelAppliesOnlyAfterTurnBoundaryOriginArrives() {
        let model = CoordinatorChatModel()

        // Agent-initiated turn streams and finishes its coordinator message before
        // its origin is known (S10 / S14).
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "msg-10", seq: 10, role: .coordinator, text: "Answering peer."))
        ))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(CoordinatorChatItem(
                id: "turn-12",
                seq: 12,
                updatedSeq: 12,
                tsMs: 1_795_000_000_012,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: true,
                    error: nil,
                    origin: nil,
                    stopReason: "completed"
                ))
            ))
        ))
        XCTAssertTrue(model.peerTurnMessageIDs.isEmpty, "peer label must wait until origin arrives")

        // Usage update mutates the closing TurnBoundary in place with origin = .peer.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(CoordinatorChatItem(
                id: "turn-12",
                seq: 12,
                updatedSeq: 13,
                tsMs: 1_795_000_000_012,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: true,
                    error: nil,
                    origin: .peer,
                    stopReason: "completed"
                ))
            ))
        ))
        XCTAssertEqual(model.peerTurnMessageIDs, ["msg-10"])
    }

    @MainActor
    func testGenerationChangeResetsStateAndIgnoresSupersededFetch() {
        let model = CoordinatorChatModel()
        var fetchCalls: [UInt64] = []
        var reqCounter = 0
        model.fetch = { afterSeq in
            fetchCalls.append(afterSeq)
            reqCounter += 1
            return "fetch-\(reqCounter)"
        }

        model.appSessionRegistered()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessageItem(id: "msg-1", seq: 1, role: .coordinator, text: "Old gen")],
                lastSeq: 1,
                state: makeState(phase: .idle, lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )

        // Start a resync fetch against gen-1.
        model.handleResyncRequired()
        XCTAssertEqual(fetchCalls, [0, 1])

        // Before fetch-2 returns, gen-2 starts.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-2",
            update: .state(makeState(phase: .starting, lastSeq: 0))
        ))
        XCTAssertEqual(model.generation, "gen-2")
        XCTAssertTrue(model.items.isEmpty)
        XCTAssertEqual(fetchCalls, [0, 1, 0])

        // Late fetch-2 reply from gen-1 must be ignored.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessageItem(id: "msg-1", seq: 1, role: .coordinator, text: "Stale")],
                lastSeq: 1,
                state: makeState(phase: .idle, lastSeq: 1),
                inProgress: nil
            )),
            requestId: "fetch-2"
        )
        XCTAssertEqual(model.generation, "gen-2")
        XCTAssertTrue(model.items.isEmpty)

        // fetch-3 populates gen-2 cleanly.
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-2",
                items: [makeMessageItem(id: "msg-2", seq: 2, role: .engine, text: "New brief")],
                lastSeq: 2,
                state: makeState(phase: .idle, lastSeq: 2),
                inProgress: nil
            )),
            requestId: "fetch-3"
        )
        XCTAssertEqual(model.items.map(\.id), ["msg-2"])
    }

    @MainActor
    func testFailureStateSwitchToTerminalAndRevealErrorHandling() {
        let model = CoordinatorChatModel()
        var switchCount = 0
        var revealedIDs: [String] = []
        model.switchToTerminalCoordinator = { switchCount += 1 }
        model.revealWorkItem = { id in
            revealedIDs.append(id)
            return "rev-\(revealedIDs.count)"
        }

        // Failed state surfaces the failure card even before any attach.
        model.apply(CoordinatorChatTopicEvent(
            generation: "",
            update: .state(makeState(phase: .failed(reason: "adapter missing"), authState: .unauthenticated))
        ))
        XCTAssertTrue(model.shouldShowInWorkPanel)
        XCTAssertEqual(model.failureReason, "adapter missing")

        // Clicking Switch to terminal coordinator guards against double-click.
        model.requestSwitchToTerminalCoordinator()
        model.requestSwitchToTerminalCoordinator()
        XCTAssertEqual(switchCount, 1)
        XCTAssertTrue(model.isSwitchingToTerminal)

        // If the switch fails, the button unlocks and displays the error.
        model.noteSwitchToTerminalFailed("recreate_coordinator: busy")
        XCTAssertFalse(model.isSwitchingToTerminal)
        XCTAssertEqual(model.failureReason, "recreate_coordinator: busy")

        // Retrying and succeeding on terminal attach clears failure state.
        model.requestSwitchToTerminalCoordinator()
        XCTAssertEqual(switchCount, 2)
        model.coordinatorAttached(backend: .terminal)
        XCTAssertFalse(model.isSwitchingToTerminal)
        XCTAssertFalse(model.shouldShowInWorkPanel)
        XCTAssertNil(model.failureReason)

        // Work-item reveal request tracks its request id and claims its own errors.
        model.requestRevealWorkItem("T42")
        XCTAssertEqual(revealedIDs, ["T42"])
        XCTAssertTrue(model.handleRequestError("reveal_work_item: no item T42 in product", requestId: "rev-1"))
        XCTAssertEqual(model.revealErrorMessage, "no item T42 in product")
        XCTAssertFalse(model.handleRequestError("unrelated error", requestId: "other-req"))

        model.dismissRevealError()
        XCTAssertNil(model.revealErrorMessage)
    }

    @MainActor
    func testChatViewModelSwitchToTerminalSkipsStaleRecreateWhenNotAttachedToChat() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        vm.engine.outboundRecorder = { sent.append($0) }

        // Cold-start failure (no attached coordinator): only disables the flag.
        vm.coordinatorChat.requestSwitchToTerminalCoordinator()
        XCTAssertEqual(sent.count, 1)
        XCTAssertEqual(sent[0]["type"] as? String, "set_feature_flag")
        XCTAssertEqual(sent[0]["name"] as? String, "coordinator_native_chat")
        XCTAssertEqual(sent[0]["enabled"] as? Bool, false)

        // Attached to chat backend: disables flag AND requests forced recreate.
        sent.removeAll()
        vm.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-chat-live",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/t.sock",
            newerInstalledClaudeVersion: nil,
            backend: .chat
        ))
        sent.removeAll()
        vm.coordinatorChat.requestSwitchToTerminalCoordinator()
        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[0]["type"] as? String, "set_feature_flag")
        XCTAssertEqual(sent[1]["type"] as? String, "recreate_coordinator")
        XCTAssertEqual(sent[1]["expected_spawn_token"] as? String, "tok-chat-live")
        XCTAssertEqual(sent[1]["force_without_handoff"] as? Bool, true)
    }
}
