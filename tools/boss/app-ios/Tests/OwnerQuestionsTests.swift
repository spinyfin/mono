import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

private final class DynamicQuestionTransport: BoardTransport, Sendable {
    private let requestedSections = Mutex<[[Boss_Client_V1_NavigatorSection]]>([])
    private let capabilities: Mutex<Set<String>>
    private let capabilityContinuation = Mutex<AsyncStream<Set<String>>.Continuation?>(nil)
    private let frames: @Sendable ([Boss_Client_V1_NavigatorSection], StreamStore<NavigatorProjection>.Deliver) async throws -> Void

    init(
        initialCapabilities: Set<String> = [],
        frames: @escaping @Sendable ([Boss_Client_V1_NavigatorSection], StreamStore<NavigatorProjection>.Deliver) async throws -> Void = { _, _ in
            try await Task.sleep(for: .seconds(60))
        }
    ) {
        self.capabilities = Mutex(initialCapabilities)
        self.frames = frames
    }

    var recordedSections: [[Boss_Client_V1_NavigatorSection]] {
        requestedSections.withLock { $0 }
    }

    func setCapabilities(_ next: Set<String>) {
        capabilities.withLock { $0 = next }
        _ = capabilityContinuation.withLock { $0?.yield(next) }
    }

    func hasCapability(_ name: String) async -> Bool {
        capabilities.withLock { $0.contains(name) }
    }

    func capabilityUpdates() -> AsyncStream<Set<String>>? {
        AsyncStream { continuation in
            capabilityContinuation.withLock { $0 = continuation }
            continuation.yield(capabilities.withLock { $0 })
        }
    }

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        requestedSections.withLock { $0.append(sections) }
        let handler = frames
        return NavigatorStreamStore(projection: NavigatorProjection()) { _, deliver in
            try await handler(sections, deliver)
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        throw RPCError(code: .notFound, message: "missing \(workItemID)")
    }
}

private func questionSummary(
    id: String,
    workItemID: String = "rev-1",
    text: String = "Split PR?",
    askedAt: String = "100",
    preparing: Bool = false,
    version: String = "v1"
) -> Boss_Client_V1_OwnerQuestionSummary {
    var summary = Boss_Client_V1_OwnerQuestionSummary()
    summary.questionID = id
    summary.workItemID = workItemID
    summary.text = text
    summary.kind = .yesNo
    summary.askedAt = askedAt
    summary.preparing = preparing
    summary.contentVersion = version
    return summary
}

private func navCard(
    id: String,
    section: Boss_Client_V1_NavigatorSection,
    sortKey: String,
    questions: [Boss_Client_V1_OwnerQuestionSummary] = [],
    mergeState: Boss_Client_V1_MergeState? = nil
) -> Boss_Client_V1_NavigatorCard {
    var card = Boss_Client_V1_NavigatorCard()
    card.rootID = id
    card.productID = "prod-a"
    card.title = id
    card.section = section
    card.sortKey = sortKey
    card.ownerQuestions = questions
    if let mergeState {
        card.merge.state = mergeState
    }
    return card
}

private func snapshotFrame(seq: UInt64 = 1, cards: [Boss_Client_V1_NavigatorCard]) -> [Boss_Client_V1_NavigatorFrame] {
    var cursor = Boss_Client_V1_Cursor()
    cursor.epochID = "nav-epoch"
    cursor.seq = seq
    var snapshot = Boss_Client_V1_NavigatorSnapshot()
    snapshot.cards = cards
    var snapFrame = Boss_Client_V1_NavigatorFrame()
    snapFrame.cursor = cursor
    snapFrame.body = .snapshot(snapshot)
    var caughtUp = Boss_Client_V1_NavigatorFrame()
    caughtUp.cursor = cursor
    caughtUp.body = .caughtUp(Boss_Client_V1_CaughtUp())
    return [snapFrame, caughtUp]
}

private func deltaFrame(
    baseSeq: UInt64,
    seq: UInt64,
    upserted: [Boss_Client_V1_NavigatorCard] = [],
    removed: [String] = []
) -> Boss_Client_V1_NavigatorFrame {
    var frame = Boss_Client_V1_NavigatorFrame()
    frame.cursor.epochID = "nav-epoch"
    frame.cursor.seq = seq
    var delta = Boss_Client_V1_NavigatorDelta()
    delta.baseSeq = baseSeq
    delta.upsertedCards = upserted
    delta.removedRootIds = removed
    frame.body = .delta(delta)
    return frame
}

@MainActor
final class OwnerQuestionsTests: XCTestCase {
    func testOnlyRealOpenQuestionsEnterNeedsAttentionAndWinOverMerge() async throws {
        let nonQuestion = navCard(id: "parked", section: .needsAttention, sortKey: "0|000|parked")
        let familyTwoQuestions = navCard(
            id: "root-two",
            section: .needsAttention,
            sortKey: "0|0100|root-two",
            questions: [
                questionSummary(id: "q-old", workItemID: "rev-a", text: "Oldest?", askedAt: "100"),
                questionSummary(id: "q-new", workItemID: "rev-b", text: "Newer?", askedAt: "200"),
            ]
        )
        let questionPlusMerge = navCard(
            id: "root-merge",
            section: .needsAttention,
            sortKey: "0|0050|root-merge",
            questions: [questionSummary(id: "q-merge", workItemID: "rev-m", text: "Pause merge?", askedAt: "50")],
            mergeState: .inQueue
        )
        let ready = navCard(id: "ready-1", section: .ready, sortKey: "0-a")

        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions, BoardCapabilities.mergeWhenReady],
            frames: { _, deliver in
                for frame in snapshotFrame(cards: [nonQuestion, familyTwoQuestions, questionPlusMerge, ready]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([Boss_Client_V1_ProductSummary.with { $0.productID = "prod-a"; $0.name = "Alpha" }])
        board.activate()
        defer { board.stop() }

        try await waitUntil { board.needsAttentionCards.count == 2 }
        XCTAssertEqual(board.needsAttentionCards.map(\.rootID), ["root-merge", "root-two"])
        XCTAssertEqual(board.needsAttentionCards[1].ownerQuestions.count, 2)
        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])
        XCTAssertTrue(board.mergingCards.isEmpty)
        XCTAssertTrue(board.workingCards.isEmpty)
    }

    func testNewPhoneWithOldEngineNeverRequestsNeedsAttentionAndResubscribesWhenCapabilityChanges() async throws {
        let askedCard = navCard(
            id: "root-q",
            section: .needsAttention,
            sortKey: "0|100|root-q",
            questions: [questionSummary(id: "q-1")]
        )
        let readyCard = navCard(id: "ready-1", section: .ready, sortKey: "0-a")
        let transport = DynamicQuestionTransport(
            initialCapabilities: [],
            frames: { sections, deliver in
                let cards = sections.contains(.needsAttention) ? [askedCard, readyCard] : [readyCard]
                for frame in snapshotFrame(cards: cards) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([Boss_Client_V1_ProductSummary.with { $0.productID = "prod-a"; $0.name = "Alpha" }])
        board.activate()
        defer { board.stop() }

        try await waitUntil { board.status == .live }
        XCTAssertEqual(transport.recordedSections, [[.working, .ready]])
        XCTAssertTrue(board.needsAttentionCards.isEmpty)
        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])

        // Capability arrives: resubscribe requesting NeedsAttention.
        transport.setCapabilities([BoardCapabilities.ownerQuestions])
        try await waitUntil { board.needsAttentionCards.map(\.rootID) == ["root-q"] }
        XCTAssertEqual(transport.recordedSections.last, [.working, .ready, .needsAttention])

        // Capability turns off: cached question data disappears immediately and resubscribes without NeedsAttention.
        transport.setCapabilities([])
        try await waitUntil { !board.hasOwnerQuestions }
        XCTAssertTrue(board.needsAttentionCards.isEmpty)
        XCTAssertTrue(board.liveOwnerQuestions(rootID: "root-q").isEmpty)
        XCTAssertEqual(board.ownerQuestionsSignature(rootID: "root-q"), "")
        try await waitUntil { transport.recordedSections.last == [.working, .ready] }
    }

    func testNeedsAttentionAppearsLiveUpdatesSignatureOnRewordAndDisappearsWhenResolved() async throws {
        let ready = navCard(id: "root-1", section: .ready, sortKey: "0-a")
        let gate1 = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let gate2 = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let gate3 = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions],
            frames: { sections, deliver in
                guard sections.contains(.needsAttention) else {
                    try await Task.sleep(for: .seconds(60))
                    return
                }
                for frame in snapshotFrame(seq: 1, cards: [ready]) {
                    guard await deliver(frame) else { return }
                }
                await withCheckedContinuation { continuation in gate1.withLock { $0 = continuation } }
                let q1 = navCard(
                    id: "root-1",
                    section: .needsAttention,
                    sortKey: "0|100|root-1",
                    questions: [questionSummary(id: "q-1", text: "Initial?", version: "v1")]
                )
                guard await deliver(deltaFrame(baseSeq: 1, seq: 2, upserted: [q1])) else { return }
                await withCheckedContinuation { continuation in gate2.withLock { $0 = continuation } }
                let q1Reworded = navCard(
                    id: "root-1",
                    section: .needsAttention,
                    sortKey: "0|100|root-1",
                    questions: [questionSummary(id: "q-1", text: "Reworded?", version: "v2")]
                )
                guard await deliver(deltaFrame(baseSeq: 2, seq: 3, upserted: [q1Reworded])) else { return }
                await withCheckedContinuation { continuation in gate3.withLock { $0 = continuation } }
                guard await deliver(deltaFrame(baseSeq: 3, seq: 4, upserted: [ready])) else { return }
                try await Task.sleep(for: .seconds(60))
            }
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([Boss_Client_V1_ProductSummary.with { $0.productID = "prod-a"; $0.name = "Alpha" }])
        board.activate()
        defer { board.stop() }

        try await waitUntil { board.readyCards.map(\.rootID) == ["root-1"] }
        XCTAssertTrue(board.needsAttentionCards.isEmpty)

        gate1.withLock { $0?.resume(); $0 = nil }
        try await waitUntil { board.needsAttentionCards.map(\.rootID) == ["root-1"] }
        XCTAssertTrue(board.readyCards.isEmpty)
        let initialSig = board.ownerQuestionsSignature(rootID: "root-1")

        gate2.withLock { $0?.resume(); $0 = nil }
        try await waitUntil { board.ownerQuestionsSignature(rootID: "root-1") != initialSig }
        XCTAssertEqual(board.needsAttentionCards[0].ownerQuestions[0].text, "Reworded?")

        gate3.withLock { $0?.resume(); $0 = nil }
        try await waitUntil { board.needsAttentionCards.isEmpty }
        XCTAssertEqual(board.readyCards.map(\.rootID), ["root-1"])
    }

    func testQuestionFormattingHandlesLabelsRecommendationsAndSafeFileLinks() {
        var subject = Boss_Client_V1_OwnerQuestionSubject()
        subject.prNumber = 1485
        subject.prURL = "https://github.com/spinyfin/mono/pull/1485"
        XCTAssertEqual(
            OwnerQuestionFormatting.fileURL(path: "tools/boss/app-ios/Sources/RootShellView.swift", subject: subject)?.absoluteString,
            "https://github.com/spinyfin/mono/blob/refs/pull/1485/head/tools/boss/app-ios/Sources/RootShellView.swift"
        )
        XCTAssertNil(OwnerQuestionFormatting.fileURL(path: "../secret", subject: subject))

        var waitQ = Boss_Client_V1_OwnerQuestion()
        waitQ.kind = .yesNoWait
        waitQ.explanation = "Context:\nNeeds profile.\nYes:\nGo.\nNo:\nWait.\nRecommendation:\nI recommend No because signing breaks."
        XCTAssertEqual(OwnerQuestionFormatting.yesNoLabels(for: waitQ).no, "No, wait")
        XCTAssertEqual(OwnerQuestionFormatting.recommendedYesNo(for: waitQ), "No, wait")

        var stopped = Boss_Client_V1_OwnerQuestion()
        stopped.questionID = "oq_incomplete_1"
        XCTAssertEqual(OwnerQuestionFormatting.stoppedReason(for: stopped), "The worker gave no reason")
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(3)
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition())
    }
}
