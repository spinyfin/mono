import Foundation
import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class CoordinatorChatModelTests: XCTestCase {
    @MainActor
    private func codexState(
        usage: CoordinatorChatUsage?, phase: CoordinatorChatConnectionPhase = .idle
    ) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated, cancelRequested: false, lastSeq: 10, phase: phase,
            supportsAsyncTasks: true, supportsBackgroundSubagents: false,
            agentName: "@agentclientprotocol/codex-acp", agentVersion: "2.14.1-boss.1",
            mode: "read-only", model: "gpt-6.2-sol", sessionId: "codex-session", usage: usage
        )
    }

    @MainActor
    func testCodexUsageSurvivesReconnectAndResetsWithTheGeneration() {
        let model = CoordinatorChatModel()
        let usage = CoordinatorChatUsage(size: 400_000, used: 24_000, limitKind: .contextWindow, model: "gpt-6.2-sol")
        model.loadFixture(generation: "codex-generation", items: [], state: codexState(usage: usage))
        XCTAssertEqual(model.statusSummary.contextLabel, "Context 6% · 24k of 400k window")
        XCTAssertEqual(model.connectionState.agentName, "@agentclientprotocol/codex-acp")
        XCTAssertEqual(model.connectionState.model, "gpt-6.2-sol")
        XCTAssertNil(model.connectionState.usage?.costAmount)
        model.connectionLost()
        model.appSessionRegistered()
        model.apply(CoordinatorChatTopicEvent(generation: "codex-generation", update: .state(codexState(usage: usage))))
        XCTAssertEqual(model.connectionState.usage, usage)
        XCTAssertTrue(model.transcriptItems.isEmpty)
        model.apply(CoordinatorChatTopicEvent(generation: "next-generation", update: .state(codexState(usage: nil))))
        XCTAssertNil(model.connectionState.usage)
        XCTAssertNil(model.statusSummary.contextLabel)
        let unknown = CoordinatorChatUsage(size: 0, used: 24_000, model: "gpt-6.2-sol")
        model.apply(CoordinatorChatTopicEvent(generation: "next-generation", update: .state(codexState(usage: unknown))))
        XCTAssertEqual(model.statusSummary.contextLabel, "Context 24k used · effective limit not reported")
        XCTAssertNil(model.statusSummary.contextFraction)
    }

    @MainActor
    func testCodexUsageStatusCaptures() throws {
        // Render the status row with and without context-window provenance
        // across known-window, unknown-limit, unreported-usage and failed states.
        for withProvenance in [false, true] {
            let known = CoordinatorChatModel()
            known.loadFixture(items: [], state: codexState(usage: CoordinatorChatUsage(
                size: 400_000, used: 24_000, limitKind: withProvenance ? .contextWindow : nil,
                model: withProvenance ? "gpt-6.2-sol" : nil
            )))
            let unknown = CoordinatorChatModel()
            unknown.loadFixture(items: [], state: codexState(usage: CoordinatorChatUsage(size: 0, used: 24_000)))
            let empty = CoordinatorChatModel()
            empty.loadFixture(items: [], state: codexState(usage: nil))
            let failed = CoordinatorChatModel()
            failed.loadFixture(items: [], state: codexState(usage: nil, phase: .failed(reason: "Connection lost")))
            let host = NSHostingView(rootView: VStack(alignment: .leading, spacing: 16) {
                Text("Codex · reported window").font(.caption)
                CoordinatorChatStatusRow(model: known)
                Text("Codex · unknown limit").font(.caption)
                CoordinatorChatStatusRow(model: unknown)
                Text("Codex · usage not reported").font(.caption)
                CoordinatorChatStatusRow(model: empty)
                Text("Codex · connection failed before usage").font(.caption)
                CoordinatorChatStatusRow(model: failed)
            }.padding(16).frame(width: 620, height: 320).background(Color(nsColor: .windowBackgroundColor)))
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(x: 0, y: 0, width: 620, height: 320)
            host.layoutSubtreeIfNeeded()
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
            XCTAssertGreaterThan(data.count, 1000)
            if let directory = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
                let name = withProvenance ? "codex-usage-with-provenance.png" : "codex-usage-without-provenance.png"
                try data.write(to: URL(fileURLWithPath: directory).appendingPathComponent(name))
            }
        }
    }

    /// A model whose streaming publish timer runs on a manual clock.
    @MainActor
    private func makeClockedModel(publishInterval: Duration) -> (ManualRefetchClock, CoordinatorChatModel) {
        let clock = ManualRefetchClock()
        let model = CoordinatorChatModel(clock: clock.refetchClock, publishInterval: publishInterval)
        clock.timersHeld = { [weak model] in model?.hasPendingStreamingFlushForTesting == true ? 1 : 0 }
        return (clock, model)
    }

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
        let (_, model) = makeClockedModel(publishInterval: .zero)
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
        let (_, model) = makeClockedModel(publishInterval: .zero)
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
        let (clock, model) = makeClockedModel(publishInterval: .milliseconds(125))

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

        await clock.advance(by: .milliseconds(100))
        XCTAssertEqual(model.streamingDisplay?.activeTail, "First paragraph.")

        await clock.advance(by: .milliseconds(25))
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

        // Tilde fences and quoted backtick fences use the same shared helper
        // as the linkifier, so a blank line inside either stays in the block.
        let tildeQuoted = """
        Lead.

        ~~~text
        inside

        still inside
        ~~~

        > ```
        > quoted

        > still quoted
        > ```

        Tail
        """
        let tildeSplit = CoordinatorChatMarkdownSplitter.split(tildeQuoted)
        XCTAssertEqual(tildeSplit.settledBlocks.count, 3)
        XCTAssertEqual(tildeSplit.settledBlocks[0].markdown, "Lead.")
        XCTAssertEqual(
            tildeSplit.settledBlocks[1].markdown,
            "~~~text\ninside\n\nstill inside\n~~~"
        )
        XCTAssertEqual(
            tildeSplit.settledBlocks[2].markdown,
            "> ```\n> quoted\n\n> still quoted\n> ```"
        )
        XCTAssertEqual(tildeSplit.activeTail, "Tail")
    }

    @MainActor
    func testTurnSourceUpdatesWhenDelayedOriginArrives() {
        let model = CoordinatorChatModel()

        // Agent-initiated turn streams and finishes its coordinator message before
        // its origin is known; the origin only arrives with the turn boundary.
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
        XCTAssertEqual(model.transcriptItems.map(\.id), ["turn-12", "msg-10"])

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
                    stopReason: "completed",
                    originDetail: #"{"kind":"peer","name":"Build check","body":"Ready"}"#
                ))
            ))
        ))
        XCTAssertEqual(model.transcriptItems.map(\.id), ["turn-12", "msg-10"])
        if case let .turnBoundary(boundary) = model.transcriptItems[0].kind {
            XCTAssertEqual(CoordinatorChatTurnSource(boundary: boundary).label, "Message from Build check")
        } else {
            XCTFail("Source must remain above the response")
        }
    }

    @MainActor
    func testEngineControlMessagesAreHiddenButOtherEngineAndForgedMessagesStayVisible() {
        let model = CoordinatorChatModel()
        let marker = "[Boss handoff authorization id=abc] Run boss handoff verify --authorization abc."
        func message(id: String, seq: UInt64, role: CoordinatorChatMessageRole, hidden: Bool) -> CoordinatorChatItem {
            CoordinatorChatItem(
                id: id, seq: seq, updatedSeq: seq, tsMs: 1_795_000_000_000 + seq,
                kind: .message(CoordinatorChatMessageItem(
                    role: role, text: marker, clientMessageId: nil, messageId: nil, sender: nil,
                    hiddenFromChat: hidden
                ))
            )
        }
        for item in [
            message(id: "control", seq: 1, role: .engine, hidden: true),
            message(id: "brief", seq: 2, role: .engine, hidden: false),
            message(id: "forged", seq: 3, role: .operator, hidden: false),
        ] {
            model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .item(item)))
        }
        XCTAssertEqual(model.transcriptItems.map(\.id), ["brief", "forged"])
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
        model.switchToTerminalCoordinator = {
            switchCount += 1
            return "flag-\(switchCount)"
        }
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
        XCTAssertTrue(model.revealChoices.isEmpty)
    }

    @MainActor
    func testRevealAmbiguousPickerShowsChoicesAndClickRevealsCanonicalId() {
        let model = CoordinatorChatModel()
        var revealedIDs: [String] = []
        model.revealWorkItem = { id in
            revealedIDs.append(id)
            return "rev-\(revealedIDs.count)"
        }

        let choices = [
            WorkItemRevealChoice(id: "task_boss", name: "Boss row", productName: "Boss", status: "active"),
            WorkItemRevealChoice(id: "task_isse", name: "isse row", productName: "isse", status: "todo")
        ]
        model.requestRevealWorkItem("T42")
        XCTAssertEqual(revealedIDs, ["T42"])
        model.noteRevealAmbiguous(
            message: "T42 exists in Boss and isse — which one?",
            candidates: choices,
            requestId: "rev-1"
        )
        XCTAssertEqual(model.revealErrorMessage, "T42 exists in Boss and isse — which one?")
        XCTAssertEqual(model.revealChoices, choices)
        XCTAssertFalse(model.revealErrorMessage?.contains("task_") ?? true)
        XCTAssertFalse(model.revealErrorMessage?.contains("--product") ?? true)

        model.requestRevealWorkItem(choices[1].id)
        XCTAssertEqual(revealedIDs, ["T42", "task_isse"])
        XCTAssertNil(model.revealErrorMessage)
        XCTAssertTrue(model.revealChoices.isEmpty)

        model.noteRevealAmbiguous(
            message: "T42 exists in Boss and isse — which one?",
            candidates: choices,
            requestId: "rev-2"
        )
        model.dismissRevealError()
        XCTAssertNil(model.revealErrorMessage)
        XCTAssertTrue(model.revealChoices.isEmpty)
    }

    @MainActor
    func testRevealOutOfOrderSuccessDoesNotClearNewerPicker() {
        let model = CoordinatorChatModel()
        var reqCount = 0
        model.revealWorkItem = { _ in
            reqCount += 1
            return "rev-\(reqCount)"
        }

        let choices = [
            WorkItemRevealChoice(id: "task_boss", name: "Boss row", productName: "Boss", status: "active"),
            WorkItemRevealChoice(id: "task_isse", name: "isse row", productName: "isse", status: "todo")
        ]

        // Click a resolvable link (rev-1), then an ambiguous link (rev-2).
        model.requestRevealWorkItem("T7")
        model.requestRevealWorkItem("T42")

        // The newer ambiguity reply arrives first and opens the picker.
        model.noteRevealAmbiguous(
            message: "T42 exists in Boss and isse — which one?",
            candidates: choices,
            requestId: "rev-2"
        )
        XCTAssertEqual(model.revealErrorMessage, "T42 exists in Boss and isse — which one?")
        XCTAssertEqual(model.revealChoices, choices)

        // The older success reply arrives later and must not clear the picker.
        model.noteRevealSucceeded(id: "task_seven", requestId: "rev-1")
        XCTAssertEqual(model.revealErrorMessage, "T42 exists in Boss and isse — which one?")
        XCTAssertEqual(model.revealChoices, choices)
    }

    @MainActor
    func testRevealLateAmbiguousReplyForSupersededOrDismissedRequestIsIgnored() {
        let model = CoordinatorChatModel()
        var reqCount = 0
        model.revealWorkItem = { _ in
            reqCount += 1
            return "rev-\(reqCount)"
        }

        let staleChoices = [
            WorkItemRevealChoice(id: "task_boss", name: "Boss row", productName: "Boss", status: "active"),
            WorkItemRevealChoice(id: "task_isse", name: "isse row", productName: "isse", status: "todo")
        ]

        // Click rev-1, then supersede with rev-2.
        model.requestRevealWorkItem("T42")
        model.requestRevealWorkItem("T9")
        model.noteRevealSucceeded(id: "task_nine", requestId: "rev-2")

        // Late ambiguity reply for rev-1 must not reopen the picker.
        model.noteRevealAmbiguous(
            message: "T42 exists in Boss and isse — which one?",
            candidates: staleChoices,
            requestId: "rev-1"
        )
        XCTAssertNil(model.revealErrorMessage)
        XCTAssertTrue(model.revealChoices.isEmpty)

        // Late error for a superseded request is still claimed, but must not overwrite banner.
        model.requestRevealWorkItem("T42")
        model.requestRevealWorkItem("T9")
        XCTAssertTrue(model.handleRequestError("reveal_work_item: stale error", requestId: "rev-3"))
        XCTAssertNil(model.revealErrorMessage)

        // Dismissing invalidates the in-flight request so a delayed picker reply is ignored.
        model.dismissRevealError()
        model.noteRevealAmbiguous(
            message: "T9 exists in Boss and isse — which one?",
            candidates: staleChoices,
            requestId: "rev-4"
        )
        XCTAssertNil(model.revealErrorMessage)
        XCTAssertTrue(model.revealChoices.isEmpty)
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

    // MARK: - Fetch snapshots versus newer pushes

    @MainActor
    private func makeFetchingModel() -> (CoordinatorChatModel, requests: () -> [UInt64]) {
        let model = CoordinatorChatModel()
        var calls: [UInt64] = []
        model.fetch = { afterSeq in
            calls.append(afterSeq)
            return "fetch-\(calls.count)"
        }
        model.appSessionRegistered()
        return (model, { calls })
    }

    @MainActor
    func testFullFetchKeepsItemsAndFinalizedReplyPushedAfterSnapshot() {
        let (model, _) = makeFetchingModel()
        // The snapshot was taken while "reply" was still streaming...
        let snapshotInProgress = CoordinatorChatInProgressMessage(
            itemId: "reply", startedSeq: 6, updatedSeq: 6, role: .coordinator, text: "Hel"
        )
        // ...but the final item is pushed before the response arrives.
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "reply", seq: 6, updatedSeq: 9, role: .coordinator, text: "Hello"))
        ))
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessageItem(id: "q", seq: 5, role: .operator, text: "Hi")],
                lastSeq: 6,
                state: makeState(phase: .idle, lastSeq: 6),
                inProgress: snapshotInProgress
            )),
            requestId: "fetch-1"
        )
        XCTAssertEqual(model.items.map(\.id), ["q", "reply"])
        XCTAssertNil(model.streamingDisplay, "a finalized reply must not reappear as a streaming tail")
    }

    @MainActor
    func testFetchDoesNotOverwriteNewerStreamingDeltaOrState() {
        let (model, _) = makeFetchingModel()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "reply", seq: 8, offset: 0, text: "Hello there"))
        ))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .state(makeState(phase: .failed(reason: "adapter exited"), lastSeq: 9))
        ))
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 6,
                state: makeState(phase: .idle, lastSeq: 6),
                inProgress: CoordinatorChatInProgressMessage(
                    itemId: "reply", startedSeq: 6, updatedSeq: 7, role: .coordinator, text: "Hel"
                )
            )),
            requestId: "fetch-1"
        )
        XCTAssertEqual(model.connectionState.lastSeq, 9, "older snapshot state must not replace a newer pushed state")
        XCTAssertEqual(model.failureReason, "adapter exited")
        XCTAssertNil(model.streamingDisplay, "a failed state must not restore a snapshot in-progress tail")
        XCTAssertFalse(model.hasPendingStreamingFlushForTesting)
    }

    @MainActor
    func testFetchWithoutInProgressKeepsNewerStreamingTail() {
        let (model, _) = makeFetchingModel()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .delta(CoordinatorChatMessageDelta(itemId: "reply", seq: 8, offset: 0, text: "Newer"))
        ))
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 6,
                state: makeState(phase: .idle, lastSeq: 6),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        XCTAssertEqual(model.streamingDisplay?.itemId, "reply")
    }

    @MainActor
    func testIncrementalFetchDoesNotResurrectFinalizedStreamingReply() {
        let (model, _) = makeFetchingModel()
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [makeMessageItem(id: "q", seq: 5, role: .operator, text: "Hi")],
                lastSeq: 5,
                state: makeState(phase: .idle, lastSeq: 5),
                inProgress: nil
            )),
            requestId: "fetch-1"
        )
        model.handleResyncRequired()
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "reply", seq: 6, updatedSeq: 9, role: .coordinator, text: "Done"))
        ))
        model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-1",
                items: [],
                lastSeq: 7,
                state: makeState(phase: .idle, lastSeq: 7),
                inProgress: CoordinatorChatInProgressMessage(
                    itemId: "reply", startedSeq: 6, updatedSeq: 7, role: .coordinator, text: "Do"
                )
            )),
            requestId: "fetch-2"
        )
        XCTAssertEqual(model.items.map(\.id), ["q", "reply"])
        XCTAssertNil(model.streamingDisplay)
    }

    // MARK: - Switching to the terminal coordinator

    @MainActor
    func testFailedStatePushEndsSwitchingToTerminal() {
        let model = CoordinatorChatModel()
        model.switchToTerminalCoordinator = { "flag-1" }
        model.apply(CoordinatorChatTopicEvent(
            generation: "",
            update: .state(makeState(phase: .failed(reason: "adapter missing"), authState: .unauthenticated))
        ))
        model.requestSwitchToTerminalCoordinator()
        XCTAssertTrue(model.isSwitchingToTerminal)
        model.apply(CoordinatorChatTopicEvent(
            generation: "",
            update: .state(makeState(phase: .failed(reason: "terminal attach failed"), authState: .unauthenticated))
        ))
        XCTAssertFalse(model.isSwitchingToTerminal)
        XCTAssertEqual(model.failureReason, "terminal attach failed")
    }

    @MainActor
    func testFeatureFlagErrorEndsSwitchingToTerminal() {
        let vm = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        vm.engine.simulateConnectedForTesting = true
        let bound = vm.coordinatorChat.switchToTerminalCoordinator
        var flagRequestId: String?
        vm.coordinatorChat.switchToTerminalCoordinator = {
            flagRequestId = bound()
            return flagRequestId
        }
        vm.coordinatorChat.requestSwitchToTerminalCoordinator()
        XCTAssertTrue(vm.coordinatorChat.isSwitchingToTerminal)
        XCTAssertNotNil(flagRequestId)

        vm.applyEventForTest(.workError(message: "set_feature_flag: disk full", requestId: flagRequestId))
        XCTAssertFalse(vm.coordinatorChat.isSwitchingToTerminal)
        XCTAssertEqual(vm.coordinatorChat.failureReason, "set_feature_flag: disk full")
    }

    @MainActor
    func testStaleBackendNotRunningReasonDoesNotReplaceTerminalCoordinator() {
        let model = CoordinatorChatModel()
        model.coordinatorAttached(backend: .terminal)
        model.apply(.backendNotRunning(reason: "adapter crashed earlier"), requestId: nil)
        XCTAssertFalse(model.shouldShowInWorkPanel)
    }

    @MainActor
    func testTranscriptItemsExcludesUsageWhileFooterReflectsLatestUsage() {
        let model = CoordinatorChatModel()
        let usage1 = CoordinatorChatUsage(
            size: 1_000_000,
            used: 134_968,
            costAmount: nil,
            costCurrency: nil,
            model: "claude-opus-4-6"
        )
        let usage2 = CoordinatorChatUsage(
            size: 1_000_000,
            used: 250_000,
            costAmount: nil,
            costCurrency: nil,
            model: "claude-opus-4-6"
        )
        let toolItem = CoordinatorChatItem(
            id: "tool-1",
            seq: 2,
            updatedSeq: 2,
            tsMs: 1_795_000_000_002,
            kind: .toolCall(CoordinatorChatToolCallItem(
                toolCallId: "tc-1",
                blockedByAutoMode: false,
                status: .completed,
                title: "Read file",
                toolKind: .read,
                input: nil,
                nonExecutionKind: nil,
                output: nil,
                parentToolCallId: nil,
                toolName: nil
            ))
        )
        let usageItem1 = CoordinatorChatItem(
            id: "usage-1",
            seq: 3,
            updatedSeq: 3,
            tsMs: 1_795_000_000_003,
            kind: .usage(usage1)
        )
        let usageItem2 = CoordinatorChatItem(
            id: "usage-2",
            seq: 5,
            updatedSeq: 5,
            tsMs: 1_795_000_000_005,
            kind: .usage(usage2)
        )
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "msg-1", seq: 1, role: .operator, text: "Check status"))
        ))
        model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .item(toolItem)))
        model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .item(usageItem1)))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .item(makeMessageItem(id: "msg-2", seq: 4, role: .coordinator, text: "All good."))
        ))
        model.apply(CoordinatorChatTopicEvent(generation: "gen-1", update: .item(usageItem2)))
        model.apply(CoordinatorChatTopicEvent(
            generation: "gen-1",
            update: .state(CoordinatorChatConnectionState(
                authState: .authenticated,
                cancelRequested: false,
                lastSeq: 5,
                phase: .idle,
                supportsAsyncTasks: true,
                supportsBackgroundSubagents: true,
                agentName: "claude-agent-acp",
                agentVersion: nil,
                mode: nil,
                model: "claude-opus-4-6",
                sessionId: "sess-1",
                usage: usage2
            ))
        ))

        XCTAssertEqual(model.transcriptItems.map(\.id), ["msg-1", "tool-1", "msg-2"])
        XCTAssertEqual(model.connectionState.usage, usage2)
    }

    @MainActor
    func testDraftStateReportsOnRegistrationAttachTransitionsAndReconnect() {
        let vm = ChatViewModel(socketPath: "/tmp/unused-draft-report-test.sock")
        vm.engine.simulateConnectedForTesting = true
        var draftPayloads: [Bool] = []
        vm.engine.outboundRecorder = { payload in
            if payload["type"] as? String == "report_coordinator_draft_state",
               let hasDraft = payload["has_draft"] as? Bool {
                draftPayloads.append(hasDraft)
            }
        }

        // Before registration, editing the composer must not send reports.
        vm.coordinatorChat.draft = "unsent before connect"
        XCTAssertTrue(draftPayloads.isEmpty)

        // Registration reports the current draft state immediately.
        vm.isAppSessionRegistered = true
        vm.coordinatorChat.appSessionRegistered()
        XCTAssertEqual(draftPayloads, [true])

        // Additional typing while draft remains non-blank does not spam reports.
        vm.coordinatorChat.draft = "unsent before connect — more text"
        XCTAssertEqual(draftPayloads, [true])

        // Clearing to whitespace-only transitions has_draft -> false.
        vm.coordinatorChat.draft = "   \n  "
        XCTAssertEqual(draftPayloads, [true, false])

        // Further whitespace edits stay false without duplicate reports.
        vm.coordinatorChat.draft = ""
        XCTAssertEqual(draftPayloads, [true, false])

        // Staged image attachments alone also count as an unsent draft.
        let attachment = CoordinatorChatDraftAttachment(
            id: "att-1",
            fileURL: URL(fileURLWithPath: "/tmp/nonexistent-draft-test.png"),
            filename: "shot.png",
            isStaged: false
        )
        vm.coordinatorChat.addDraftAttachments([attachment])
        XCTAssertEqual(draftPayloads, [true, false, true])

        vm.coordinatorChat.removeDraftAttachment(id: "att-1")
        XCTAssertEqual(draftPayloads, [true, false, true, false])

        // Attaching the chat backend re-reports current state for the new session.
        vm.coordinatorPaneAttached(EngineCoordinatorAttachRequest(
            sessionName: "boss-coordinator",
            spawnToken: "tok-chat-1",
            model: "opus",
            tmuxProgram: "/opt/homebrew/bin/tmux",
            tmuxSocketPath: "/tmp/t.sock",
            newerInstalledClaudeVersion: nil,
            backend: .chat
        ))
        XCTAssertEqual(draftPayloads, [true, false, true, false, false])

        // Disconnect clears cached state; edits while disconnected do not send;
        // re-registration reports the current draft state again.
        vm.isAppSessionRegistered = false
        vm.coordinatorChat.connectionLost()
        vm.coordinatorChat.draft = "typed while offline"
        XCTAssertEqual(draftPayloads, [true, false, true, false, false])

        vm.isAppSessionRegistered = true
        vm.coordinatorChat.appSessionRegistered()
        XCTAssertEqual(draftPayloads, [true, false, true, false, false, true])
    }
}
