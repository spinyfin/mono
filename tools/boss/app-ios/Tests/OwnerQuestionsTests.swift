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
    private let handshakeAvailable = Mutex(true)
    private let capabilityContinuation = Mutex<AsyncStream<Set<String>>.Continuation?>(nil)
    private let frames: @Sendable ([Boss_Client_V1_NavigatorSection], StreamStore<NavigatorProjection>.Deliver) async throws -> Void
    private let capabilityHook: (@Sendable (String) async -> Void)?
    private let answerCalls = Mutex<[String]>([])
    private let answerOutcome = Mutex(Boss_Client_V1_OwnerQuestionAnswerOutcome.accepted)
    private let answerError = Mutex<RPCError?>(nil)
    private let holdAnswer = Mutex(false)
    private let answers = Mutex<[Boss_Client_V1_OwnerQuestionAnswer]>([])
    private let recordedAnswer = Mutex<Boss_Client_V1_OwnerQuestionAnswer?>(nil)
    private let workItem = Mutex<Boss_Client_V1_WorkItem?>(nil)

    init(
        initialCapabilities: Set<String> = [],
        capabilityHook: (@Sendable (String) async -> Void)? = nil,
        frames: @escaping @Sendable ([Boss_Client_V1_NavigatorSection], StreamStore<NavigatorProjection>.Deliver) async throws -> Void = { _, _ in
            try await Task.sleep(for: .seconds(60))
        }
    ) {
        self.capabilities = Mutex(initialCapabilities)
        self.capabilityHook = capabilityHook
        self.frames = frames
    }

    var recordedSections: [[Boss_Client_V1_NavigatorSection]] {
        requestedSections.withLock { $0 }
    }

    var recordedAnswerQuestionIDs: [String] {
        answerCalls.withLock { $0 }
    }

    var sentAnswers: [Boss_Client_V1_OwnerQuestionAnswer] {
        answers.withLock { $0 }
    }

    func setRecordedAnswer(_ answer: Boss_Client_V1_OwnerQuestionAnswer?) {
        recordedAnswer.withLock { $0 = answer }
    }

    func setWorkItemOpenQuestions(_ questionIDs: [String]?) {
        workItem.withLock { stored in
            stored = questionIDs.map { ids in
                var item = Boss_Client_V1_WorkItem()
                item.ownerQuestions = ids.map { id in
                    var question = Boss_Client_V1_OwnerQuestion()
                    question.questionID = id
                    return question
                }
                return item
            }
        }
    }

    func setAnswerOutcome(_ outcome: Boss_Client_V1_OwnerQuestionAnswerOutcome) {
        answerOutcome.withLock { $0 = outcome }
    }

    func setAnswerError(_ error: RPCError?) {
        answerError.withLock { $0 = error }
    }

    func setHoldAnswer(_ hold: Bool) {
        holdAnswer.withLock { $0 = hold }
    }

    func setCapabilities(_ next: Set<String>) {
        capabilities.withLock { $0 = next }
        _ = capabilityContinuation.withLock { $0?.yield(next) }
    }

    func setHandshakeAvailable(_ available: Bool) {
        handshakeAvailable.withLock { $0 = available }
    }

    func capabilityState(_ name: String) async -> Bool? {
        if let capabilityHook {
            await capabilityHook(name)
        }
        guard handshakeAvailable.withLock({ $0 }) else { return nil }
        return capabilities.withLock { $0.contains(name) }
    }

    func hasCapability(_ name: String) async -> Bool {
        await capabilityState(name) ?? false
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
        return NavigatorStreamStore(projection: NavigatorProjection()) { [self] _, deliver in
            try await handler(sections) { frame in
                await deliver(engineView(of: frame))
            }
        }
    }

    /// Omits question cards from snapshots while the capability is off, as the
    /// engine does. Human-driven cards stay, without their questions.
    private func engineView(of frame: Boss_Client_V1_NavigatorFrame) -> Boss_Client_V1_NavigatorFrame {
        guard !capabilities.withLock({ $0.contains(BoardCapabilities.ownerQuestions) }),
              case .snapshot(var snapshot) = frame.body
        else { return frame }
        snapshot.cards = snapshot.cards
            .filter { $0.ownerQuestions.isEmpty || $0.humanDriven }
            .map { card in
                var card = card
                card.ownerQuestions = []
                return card
            }
        var result = frame
        result.body = .snapshot(snapshot)
        return result
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        if let item = workItem.withLock({ $0 }) {
            return item
        }
        throw RPCError(code: .notFound, message: "missing \(workItemID)")
    }

    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse {
        answers.withLock { $0.append(answer) }
        answerCalls.withLock { $0.append(questionID) }
        if let error = answerError.withLock({ $0 }) {
            throw error
        }
        if holdAnswer.withLock({ $0 }) {
            try await Task.sleep(for: .seconds(60))
        }
        var response = Boss_Client_V1_AnswerOwnerQuestionResponse()
        response.questionID = questionID
        response.outcome = answerOutcome.withLock { $0 }
        if let recorded = recordedAnswer.withLock({ $0 }) {
            response.recordedAnswer = recorded
        }
        return response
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

    func testNeedsAttentionIsAlwaysRequestedWhileQuestionCardsFollowCapability() async throws {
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
        XCTAssertEqual(transport.recordedSections, [[.working, .ready, .needsAttention]])
        XCTAssertTrue(board.needsAttentionCards.isEmpty)
        XCTAssertTrue(board.liveOwnerQuestions(rootID: "root-q").isEmpty)
        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])

        // Capability arrives: a fresh subscription delivers the question card.
        transport.setCapabilities([BoardCapabilities.ownerQuestions])
        try await waitUntil { board.needsAttentionCards.map(\.rootID) == ["root-q"] }
        XCTAssertEqual(transport.recordedSections, [
            [.working, .ready, .needsAttention],
            [.working, .ready, .needsAttention],
        ])

        // Capability turns off: question card and cached question data disappear immediately.
        transport.setCapabilities([])
        try await waitUntil { !board.hasOwnerQuestions }
        XCTAssertTrue(board.needsAttentionCards.isEmpty)
        XCTAssertTrue(board.liveOwnerQuestions(rootID: "root-q").isEmpty)
        XCTAssertEqual(board.ownerQuestionsSignature(rootID: "root-q"), "")
    }

    func testHumanTasksStayInNeedsAttentionWhenOwnerQuestionsCapabilityIsOff() async throws {
        let humanCard: Boss_Client_V1_NavigatorCard = {
            var card = navCard(id: "human-1", section: .needsAttention, sortKey: "1|100|human-1")
            card.humanDriven = true
            return card
        }()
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
                let cards = sections.contains(.needsAttention) ? [humanCard, askedCard, readyCard] : [readyCard]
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
        XCTAssertEqual(transport.recordedSections, [[.working, .ready, .needsAttention]])
        XCTAssertEqual(board.needsAttentionCards.map(\.rootID), ["human-1"])
        XCTAssertTrue(board.liveOwnerQuestions(rootID: "root-q").isEmpty)
        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])
        XCTAssertTrue(board.workingCards.isEmpty)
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

    func testResumeWithFailedHandshakeKeepsCachedCardsAndSubscription() async throws {
        let ready = navCard(id: "ready-1", section: .ready, sortKey: "0-a")
        let questionCard = navCard(
            id: "root-q",
            section: .needsAttention,
            sortKey: "0|100|root-q",
            questions: [questionSummary(id: "q-1")]
        )
        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions],
            frames: { sections, deliver in
                let cards = sections.contains(.needsAttention) ? [ready, questionCard] : [ready]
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

        try await waitUntil { board.needsAttentionCards.map(\.rootID) == ["root-q"] }
        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])
        let sectionsBeforeResume = transport.recordedSections

        transport.setHandshakeAvailable(false)
        board.resume()
        try await Task.sleep(for: .milliseconds(80))

        XCTAssertEqual(board.readyCards.map(\.rootID), ["ready-1"])
        XCTAssertEqual(board.needsAttentionCards.map(\.rootID), ["root-q"])
        XCTAssertTrue(board.hasOwnerQuestions)
        XCTAssertEqual(transport.recordedSections, sectionsBeforeResume)
    }

    func testDetailFetchAheadOfStreamStaysOpenUntilLiveDisappearance() async {
        let question = Boss_Client_V1_OwnerQuestion.with {
            $0.questionID = "new-question"
            $0.text = "New question?"
        }
        let item = Boss_Client_V1_WorkItem.with { $0.ownerQuestions = [question] }
        let live = Mutex<[Boss_Client_V1_OwnerQuestionSummary]>([])
        let connected = Mutex(true)
        let model = WorkItemDetailOwnerQuestionsModel(
            fetchWorkItem: { item },
            liveSummaries: { live.withLock { $0 } },
            isStreamLiveAndCaughtUp: { connected.withLock { $0 } },
            isOwnerQuestionsEnabled: { true }
        )
        XCTAssertTrue(model.isLoading)
        await model.load()
        XCTAssertFalse(model.isLoading)
        XCTAssertEqual(model.displayedOwnerQuestions(capabilityConfirmed: true).map(\.questionID), ["new-question"])
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true).isEmpty)
        live.withLock { $0 = [questionSummary(id: "new-question", text: "New question?")] }
        model.reconcileWithLiveStream()
        connected.withLock { $0 = false }
        live.withLock { $0 = [] }
        model.reconcileWithLiveStream()
        XCTAssertEqual(model.displayedOwnerQuestions(capabilityConfirmed: true).count, 1)
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true).isEmpty)
        connected.withLock { $0 = true }
        model.reconcileWithLiveStream()
        XCTAssertTrue(model.displayedOwnerQuestions(capabilityConfirmed: true).isEmpty)
        XCTAssertEqual(model.displayedResolvedTitles(capabilityConfirmed: true), ["New question?"])
        await model.load()
        XCTAssertEqual(model.displayedOwnerQuestions(capabilityConfirmed: true).count, 1)
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true).isEmpty)
    }

    func testAnswerOwnerQuestionsCapabilityDoesNotHideQuestionsOrResubscribe() async throws {
        let askedCard = navCard(
            id: "root-q",
            section: .needsAttention,
            sortKey: "0|100|root-q",
            questions: [questionSummary(id: "q-1")]
        )
        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions],
            frames: { sections, deliver in
                let cards = sections.contains(.needsAttention) ? [askedCard] : []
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

        try await waitUntil { board.needsAttentionCards.map(\.rootID) == ["root-q"] }
        XCTAssertFalse(board.hasAnswerOwnerQuestions)
        let sectionsAfterQuestions = transport.recordedSections

        transport.setCapabilities([BoardCapabilities.ownerQuestions, BoardCapabilities.answerOwnerQuestions])
        try await waitUntil { board.hasAnswerOwnerQuestions }
        XCTAssertEqual(board.needsAttentionCards.map(\.rootID), ["root-q"])
        XCTAssertEqual(transport.recordedSections, sectionsAfterQuestions)

        transport.setCapabilities([BoardCapabilities.ownerQuestions])
        try await waitUntil { !board.hasAnswerOwnerQuestions }
        XCTAssertEqual(board.needsAttentionCards.map(\.rootID), ["root-q"])
        XCTAssertEqual(transport.recordedSections, sectionsAfterQuestions)
    }

    @MainActor
    func testAnswerControllerSendsOnceAndMapsEngineOutcomes() async throws {
        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions, BoardCapabilities.answerOwnerQuestions]
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        board.syncProducts([Boss_Client_V1_ProductSummary.with { $0.productID = "prod-a"; $0.name = "Alpha" }])
        board.activate()
        defer { board.stop() }
        try await waitUntil { board.hasAnswerOwnerQuestions }

        let controller = AnswerOwnerQuestionController(rootID: "root-q", board: board)
        controller.applyCapability(true)
        var question = Boss_Client_V1_OwnerQuestion()
        question.questionID = "oq-1"
        question.kind = .yesNo
        var yes = Boss_Client_V1_OwnerQuestionAnswerChoice()
        yes.label = "Yes"
        var no = Boss_Client_V1_OwnerQuestionAnswerChoice()
        no.label = "No"
        question.answerChoices = [yes, no]

        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .sent }
        XCTAssertEqual(transport.recordedAnswerQuestionIDs, ["oq-1"])

        transport.setAnswerOutcome(.alreadyAnswered)
        controller.applyCapturePhase(.idle, questionID: "oq-1")
        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .alreadyAnswered(recorded: nil) }

        transport.setAnswerOutcome(.noLongerOpen)
        controller.applyCapturePhase(.idle, questionID: "oq-1")
        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .noLongerOpen }

        transport.setAnswerOutcome(.refused)
        controller.applyCapturePhase(.idle, questionID: "oq-1")
        controller.choose(question, label: "Yes")
        try await waitUntil {
            if case .failed = controller.phase(for: "oq-1") { return true }
            return false
        }

        transport.setAnswerError(RPCError(code: .unavailable, message: "gone"))
        controller.applyCapturePhase(.idle, questionID: "oq-1")
        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .connectionLost }
    }

    @MainActor
    private func makeAnswerController(
        _ transport: DynamicQuestionTransport
    ) -> AnswerOwnerQuestionController {
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = AnswerOwnerQuestionController(rootID: "rev-1", board: board)
        controller.applyCapability(true)
        return controller
    }

    private func yesNoQuestion(confirms: Bool = false) -> Boss_Client_V1_OwnerQuestion {
        var question = Boss_Client_V1_OwnerQuestion()
        question.questionID = "oq-1"
        question.kind = .yesNo
        var yes = Boss_Client_V1_OwnerQuestionAnswerChoice()
        yes.label = "Yes"
        yes.needsConfirmation = confirms
        yes.confirmationEffect = confirms ? "This merges the pull request." : ""
        question.answerChoices = [yes]
        return question
    }

    private func perItemQuestion() -> Boss_Client_V1_OwnerQuestion {
        var question = Boss_Client_V1_OwnerQuestion()
        question.questionID = "oq-1"
        question.kind = .perItemChoice
        question.choices = ["Fix", "Accept"]
        question.bulkLabels = ["Fix all", "Accept all"]
        question.choiceItems = ["a", "b"].map { id in
            var item = Boss_Client_V1_OwnerQuestionChoiceItem()
            item.id = id
            item.label = id.uppercased()
            return item
        }
        return question
    }

    func testDismissingTheDialogBeforeConfirmStillSendsExactlyOnce() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        controller.choose(yesNoQuestion(confirms: true), label: "Yes")
        let pending = try XCTUnwrap(controller.pendingConfirmation)

        controller.isShowingConfirmation = false
        await controller.confirm(pending)
        await controller.confirm(pending)

        XCTAssertEqual(transport.recordedAnswerQuestionIDs, ["oq-1"])
        XCTAssertEqual(controller.phase(for: "oq-1"), .sent)
    }

    func testLostReplyWithQuestionStillOpenReportsNotSaved() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        transport.setAnswerError(RPCError(code: .unavailable, message: "gone"))
        controller.choose(yesNoQuestion(), label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .connectionLost }

        transport.setWorkItemOpenQuestions(["oq-1"])
        await controller.reconcileAfterUnknownOutcome()

        XCTAssertEqual(
            controller.phase(for: "oq-1"),
            .failed(AnswerOwnerQuestionController.notSavedMessage)
        )
        XCTAssertTrue(controller.buttonsEnabled(for: "oq-1"))
    }

    func testLostReplyWithQuestionGoneDoesNotClaimItWasSent() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        transport.setAnswerError(RPCError(code: .unavailable, message: "gone"))
        transport.setWorkItemOpenQuestions([])
        controller.choose(yesNoQuestion(), label: "Yes")

        try await waitUntil { controller.phase(for: "oq-1") == .noLongerOpen }
    }

    func testQuestionLeavingTheStreamAfterLostReplyIsNotMarkedSent() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        transport.setAnswerError(RPCError(code: .unavailable, message: "gone"))
        controller.choose(yesNoQuestion(), label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .connectionLost }

        controller.observeLiveQuestions([], streamCaughtUp: true)

        XCTAssertEqual(controller.phase(for: "oq-1"), .noLongerOpen)
    }

    func testRetryResendsTheSameAnswerAndAMatchingRecordedAnswerCountsAsSent() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        let question = yesNoQuestion()
        transport.setAnswerError(RPCError(code: .unavailable, message: "gone"))
        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .connectionLost }

        let first = try XCTUnwrap(transport.sentAnswers.first)
        transport.setAnswerError(nil)
        transport.setAnswerOutcome(.alreadyAnswered)
        transport.setRecordedAnswer(first)
        controller.retry(question)

        try await waitUntil { controller.phase(for: "oq-1") == .sent }
        XCTAssertEqual(transport.sentAnswers, [first, first])
    }

    func testADifferentRecordedAnswerIsNamed() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        var recorded = Boss_Client_V1_OwnerQuestionAnswer()
        recorded.yesNo = false
        transport.setAnswerOutcome(.alreadyAnswered)
        transport.setRecordedAnswer(recorded)
        controller.choose(yesNoQuestion(), label: "Yes")

        try await waitUntil { controller.phase(for: "oq-1") == .alreadyAnswered(recorded: "No") }
    }

    func testClosedAnswerAttemptStaysOnScreenAfterTheStreamDropsTheQuestion() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        var question = yesNoQuestion()
        question.text = "Ship it?"
        var item = Boss_Client_V1_WorkItem()
        item.ownerQuestions = [question]
        let live = Mutex([questionSummary(id: "oq-1", text: "Ship it?")])
        let fetched = Mutex(item)
        let model = WorkItemDetailOwnerQuestionsModel(
            fetchWorkItem: { fetched.withLock { $0 } },
            liveSummaries: { live.withLock { $0 } },
            isStreamLiveAndCaughtUp: { true },
            isOwnerQuestionsEnabled: { true }
        )
        await model.load()
        var recorded = Boss_Client_V1_OwnerQuestionAnswer()
        recorded.yesNo = false
        transport.setAnswerOutcome(.alreadyAnswered)
        transport.setRecordedAnswer(recorded)
        controller.choose(question, label: "Yes")
        try await waitUntil { controller.phase(for: "oq-1") == .alreadyAnswered(recorded: "No") }

        live.withLock { $0 = [] }
        fetched.withLock { $0.ownerQuestions = [] }
        await model.performRefreshNow()

        let retained = controller.closedAttemptQuestions
        XCTAssertEqual(
            model.displayedOwnerQuestions(capabilityConfirmed: true, retaining: retained).map(\.questionID),
            ["oq-1"]
        )
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true, retaining: retained).isEmpty)
    }

    func testSubmitFindingsStaysDisabledUntilEveryFindingHasAChoice() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)
        let question = perItemQuestion()

        XCTAssertFalse(controller.canSubmitFindings(question))
        controller.setFindingChoice(questionID: "oq-1", itemID: "a", choice: "Fix")
        XCTAssertFalse(controller.canSubmitFindings(question))
        controller.submitFindings(question)
        XCTAssertEqual(controller.phase(for: "oq-1"), .idle)
        controller.setFindingChoice(questionID: "oq-1", itemID: "b", choice: "Accept")
        XCTAssertTrue(controller.canSubmitFindings(question))
        controller.submitFindings(question)

        try await waitUntil { controller.phase(for: "oq-1") == .sent }
        XCTAssertEqual(transport.sentAnswers.map(\.perItem.choices), [["a": "Fix", "b": "Accept"]])
    }

    func testBulkButtonSendsItsChoiceForEveryFinding() async throws {
        let transport = DynamicQuestionTransport()
        let controller = makeAnswerController(transport)

        controller.chooseBulk(perItemQuestion(), bulkLabel: "Accept all")

        try await waitUntil { controller.phase(for: "oq-1") == .sent }
        XCTAssertEqual(transport.sentAnswers.map(\.perItem.choices), [["a": "Accept", "b": "Accept"]])
    }

    func testAnswerControllerConfirmsOnlyWhenEngineMarksTheChoice() async throws {
        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.answerOwnerQuestions]
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = AnswerOwnerQuestionController(rootID: "root-q", board: board)
        controller.applyCapability(true)
        var question = Boss_Client_V1_OwnerQuestion()
        question.questionID = "oq-park"
        question.kind = .multipleChoice
        question.choices = ["Keep going", "Park it"]
        var keep = Boss_Client_V1_OwnerQuestionAnswerChoice()
        keep.label = "Keep going"
        var park = Boss_Client_V1_OwnerQuestionAnswerChoice()
        park.label = "Park it"
        park.needsConfirmation = true
        park.confirmationEffect = "This parks the work."
        question.answerChoices = [keep, park]

        controller.choose(question, label: "Keep going")
        XCTAssertNil(controller.pendingConfirmation)
        try await waitUntil { controller.phase(for: "oq-park") == .sent }
        XCTAssertEqual(transport.recordedAnswerQuestionIDs, ["oq-park"])

        controller.applyCapturePhase(.idle, questionID: "oq-park")
        controller.choose(question, label: "Park it")
        XCTAssertEqual(controller.pendingConfirmation?.message, "This parks the work.")
        XCTAssertEqual(transport.recordedAnswerQuestionIDs.count, 1)
    }

    func testDetailModelRewordsResolvesAndRequeuesChangesDuringFetch() async throws {
        func makeItem(questions: [Boss_Client_V1_OwnerQuestion]) -> Boss_Client_V1_WorkItem {
            var item = Boss_Client_V1_WorkItem()
            item.workItemID = "root-1"
            item.rootID = "root-1"
            item.ownerQuestions = questions
            return item
        }
        func makeQuestion(
            id: String = "q-1",
            text: String,
            explanation: String,
            preparing: Bool
        ) -> Boss_Client_V1_OwnerQuestion {
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = id
            q.workItemID = "rev-1"
            q.text = text
            q.explanation = explanation
            q.preparing = preparing
            return q
        }

        let liveSummaries = Mutex<[Boss_Client_V1_OwnerQuestionSummary]>([
            questionSummary(id: "q-1", text: "Initial?", preparing: true, version: "v1")
        ])
        let caughtUp = Mutex(true)
        let fetchCount = Mutex(0)
        let gate = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let initialItem = makeItem(questions: [
            makeQuestion(text: "Initial?", explanation: "Old explanation.", preparing: true)
        ])
        let nextResult = Mutex<Result<Boss_Client_V1_WorkItem, Error>>(.success(initialItem))

        let model = WorkItemDetailOwnerQuestionsModel(
            fetchWorkItem: {
                let count = fetchCount.withLock { c -> Int in
                    c += 1
                    return c
                }
                if count == 1 {
                    await withCheckedContinuation { continuation in
                        gate.withLock { $0 = continuation }
                    }
                    return initialItem
                }
                return try nextResult.withLock { $0 }.get()
            },
            liveSummaries: { liveSummaries.withLock { $0 } },
            isStreamLiveAndCaughtUp: { caughtUp.withLock { $0 } },
            isOwnerQuestionsEnabled: { true }
        )

        // Start initial load; while it is in flight, a reword arrives on the stream.
        let loadTask = Task { await model.load() }
        try await waitUntil { gate.withLock { $0 != nil } }
        liveSummaries.withLock {
            $0 = [questionSummary(id: "q-1", text: "Reworded?", preparing: false, version: "v2")]
        }
        model.observeOwnerQuestionsUpdate()

        // Complete the first fetch with the stale initial payload; the follow-up fetch
        // must immediately run with the reworded text, explanation, and preparing=false.
        nextResult.withLock {
            $0 = .success(makeItem(questions: [
                makeQuestion(text: "Reworded?", explanation: "New explanation.", preparing: false)
            ]))
        }
        gate.withLock { $0?.resume(); $0 = nil }
        _ = await loadTask.value

        XCTAssertEqual(fetchCount.withLock { $0 }, 2)
        let displayed = model.displayedOwnerQuestions(capabilityConfirmed: true)
        XCTAssertEqual(displayed.count, 1)
        XCTAssertEqual(displayed[0].text, "Reworded?")
        XCTAssertEqual(displayed[0].explanation, "New explanation.")
        XCTAssertFalse(displayed[0].preparing)
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true).isEmpty)

        // Uncaught-up replacement stream with empty summaries must NOT hide open questions.
        caughtUp.withLock { $0 = false }
        liveSummaries.withLock { $0 = [] }
        model.reconcileWithLiveStream()
        XCTAssertEqual(model.displayedOwnerQuestions(capabilityConfirmed: true).count, 1)
        XCTAssertTrue(model.displayedResolvedTitles(capabilityConfirmed: true).isEmpty)

        // Caught-up stream drops the question while the detail fetch fails:
        // open block disappears and the resolved notice appears anyway.
        caughtUp.withLock { $0 = true }
        nextResult.withLock { $0 = .failure(RPCError(code: .unavailable, message: "offline")) }
        model.observeOwnerQuestionsUpdate()
        await model.waitForPendingRefresh()

        XCTAssertTrue(model.displayedOwnerQuestions(capabilityConfirmed: true).isEmpty)
        XCTAssertEqual(model.displayedResolvedTitles(capabilityConfirmed: true), ["Reworded?"])
    }

    func testResponseRequestedBeforeResolutionCannotReopenQuestion() async throws {
        for duringInitialLoad in [false, true] {
            for followUpFails in [false, true] {
                try await assertStaleResponseStaysResolved(
                    duringInitialLoad: duringInitialLoad,
                    followUpFails: followUpFails
                )
            }
        }
    }

    private func assertStaleResponseStaysResolved(
        duringInitialLoad: Bool,
        followUpFails: Bool
    ) async throws {
        let scenario = "duringInitialLoad=\(duringInitialLoad) followUpFails=\(followUpFails)"
        let openItem = Boss_Client_V1_WorkItem.with {
            $0.ownerQuestions = [
                Boss_Client_V1_OwnerQuestion.with {
                    $0.questionID = "q-1"
                    $0.text = "Split PR?"
                }
            ]
        }
        let live = Mutex<[Boss_Client_V1_OwnerQuestionSummary]>([questionSummary(id: "q-1")])
        let staleCall = duringInitialLoad ? 1 : 2
        let fetchCount = Mutex(0)
        let staleGate = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let followUpGate = Mutex<CheckedContinuation<Void, Never>?>(nil)
        let model = WorkItemDetailOwnerQuestionsModel(
            fetchWorkItem: {
                let count = fetchCount.withLock { c -> Int in
                    c += 1
                    return c
                }
                if count == staleCall {
                    await withCheckedContinuation { continuation in staleGate.withLock { $0 = continuation } }
                }
                if count <= staleCall { return openItem }
                await withCheckedContinuation { continuation in followUpGate.withLock { $0 = continuation } }
                if followUpFails { throw RPCError(code: .unavailable, message: "offline") }
                return Boss_Client_V1_WorkItem()
            },
            liveSummaries: { live.withLock { $0 } },
            isStreamLiveAndCaughtUp: { true },
            isOwnerQuestionsEnabled: { true }
        )

        let loadTask = Task { await model.load() }
        if !duringInitialLoad {
            _ = await loadTask.value
            model.observeOwnerQuestionsUpdate()
        }
        try await waitUntil { staleGate.withLock { $0 != nil } }

        live.withLock { $0 = [] }
        model.observeOwnerQuestionsUpdate()
        staleGate.withLock { $0?.resume(); $0 = nil }

        // The old response has been applied and the follow-up is still pending.
        try await waitUntil { followUpGate.withLock { $0 != nil } }
        XCTAssertTrue(model.displayedOwnerQuestions(capabilityConfirmed: true).isEmpty, scenario)
        XCTAssertEqual(model.displayedResolvedTitles(capabilityConfirmed: true), ["Split PR?"], scenario)

        followUpGate.withLock { $0?.resume(); $0 = nil }
        _ = await loadTask.value
        await model.waitForPendingRefresh()
        XCTAssertTrue(model.displayedOwnerQuestions(capabilityConfirmed: true).isEmpty, scenario)
        XCTAssertEqual(model.displayedResolvedTitles(capabilityConfirmed: true), ["Split PR?"], scenario)
    }

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(3)
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition())
    }

    func testHumanDrivenTasksAppearInNeedsAttentionAfterQuestionsAndExcludeWaiting() async throws {
        let q = navCard(
            id: "q-card",
            section: .needsAttention,
            sortKey: "1|q-card",
            questions: [questionSummary(id: "q1", workItemID: "q-card", text: "Ship?", askedAt: "bad")]
        )
        let ready = Boss_Client_V1_NavigatorCard.with {
            $0.rootID = "h-ready"
            $0.productID = "prod-a"
            $0.title = "h-ready"
            $0.section = .needsAttention
            $0.sortKey = "2|2|002|h-ready"
            $0.humanDriven = true
            $0.reasonLabel = "Your task"
        }
        let waiting = Boss_Client_V1_NavigatorCard.with {
            $0.rootID = "h-wait"
            $0.productID = "prod-a"
            $0.title = "h-wait"
            $0.section = .unspecified
            $0.sortKey = "3|001|h-wait"
            $0.humanDriven = true
            $0.reasonLabel = "Human work"
        }
        let nonQuestion = navCard(id: "other", section: .needsAttention, sortKey: "0|000|other")

        let transport = DynamicQuestionTransport(
            initialCapabilities: [BoardCapabilities.ownerQuestions],
            frames: { _, deliver in
                for frame in snapshotFrame(cards: [waiting, ready, q, nonQuestion]) {
                    guard await deliver(frame) else { return }
                }
                try await Task.sleep(for: .seconds(60))
            }
        )
        let vm = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        vm.syncProducts([Boss_Client_V1_ProductSummary.with { $0.productID = "prod-a"; $0.name = "Alpha" }])
        vm.activate()
        defer { vm.stop() }
        try await waitUntil { !vm.needsAttentionCards.isEmpty }

        XCTAssertEqual(vm.needsAttentionCards.map(\.rootID), ["q-card", "h-ready"])
        XCTAssertTrue(vm.readyCards.isEmpty)
        XCTAssertTrue(vm.workingCards.isEmpty)
    }
}
