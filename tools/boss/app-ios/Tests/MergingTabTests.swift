import BossClientKit
import BossClientProtocol
import GRPCCore
import XCTest

@testable import BossIOS

private struct MergingTransport: BoardTransport {
    let frames: AsyncStream<Boss_Client_V1_NavigatorFrame>
    var supportsMerge = false

    func hasCapability(_ name: String) async -> Bool {
        supportsMerge && name == BoardCapabilities.mergeWhenReady
    }

    @MainActor func navigator(productID: String, sections: [Boss_Client_V1_NavigatorSection]) -> NavigatorStreamStore {
        NavigatorStreamStore(projection: NavigatorProjection()) { _, deliver in
            for await frame in frames {
                guard await deliver(frame) else { return }
            }
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        throw RPCError(code: .notFound, message: "No fixture details")
    }
}

@MainActor
final class MergingTabTests: XCTestCase {
    func testEveryMergeStateTakesPrecedenceOverBothSectionsAndQuestionsWin() {
        for section: Boss_Client_V1_NavigatorSection in [.working, .ready] {
            for state in Boss_Client_V1_MergeState.allCases {
                var card = card(section: section, state: state)
                let expected: ShellTab
                switch state {
                case .requested, .waiting, .inQueue, .merged: expected = .merging
                default: expected = section == .working ? .inProgress : .ready
                }
                XCTAssertEqual(WorkBoardViewModel.tab(for: card), expected)
                card.clearMerge()
                XCTAssertEqual(WorkBoardViewModel.tab(for: card), section == .working ? .inProgress : .ready)
            }
        }
        // An open owner question wins over every merge state and places the card in Review.
        for state in Boss_Client_V1_MergeState.allCases {
            var card = card(section: .needsAttention, state: state)
            var summary = Boss_Client_V1_OwnerQuestionSummary()
            summary.questionID = "q-1"
            summary.text = "Pause merge?"
            card.ownerQuestions = [summary]
            XCTAssertEqual(WorkBoardViewModel.tab(for: card), .ready)
        }
    }

    func testTransitionsKeepLiveDetailIdentityAndExactlyOneList() async throws {
        let (frames, continuation) = AsyncStream<Boss_Client_V1_NavigatorFrame>.makeStream()
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: MergingTransport(frames: frames))
        board.selectProduct("alpha")
        board.activate()
        defer { continuation.finish(); board.stop() }
        var selected = card(section: .ready, state: .none)
        var snapshot = Boss_Client_V1_NavigatorSnapshot()
        snapshot.cards = [selected]
        var frame = Boss_Client_V1_NavigatorFrame()
        frame.cursor.epochID = "merging"
        frame.cursor.seq = 1
        frame.body = .snapshot(snapshot)
        continuation.yield(frame)
        try await wait { board.liveCard(rootID: selected.rootID) != nil }
        let detail = MergeWhenReadyController(card: selected, board: board)
        detail.applyLoaded(workItem: nil, hasCapability: true)
        for (offset, state) in [Boss_Client_V1_MergeState.requested, .waiting, .inQueue, .droppedOut, .requested, .merged].enumerated() {
            selected.merge.state = state
            selected.merge.detail = "Update \(offset)"
            selected.section = state == .waiting ? .working : .ready
            var delta = Boss_Client_V1_NavigatorDelta()
            delta.baseSeq = UInt64(offset + 1)
            delta.upsertedCards = [selected]
            frame.cursor.seq = UInt64(offset + 2)
            frame.body = .delta(delta)
            continuation.yield(frame)
            try await wait { board.liveCard(rootID: selected.rootID)?.merge.detail == selected.merge.detail }
            let lists = [board.readyCards, board.workingCards, board.mergingCards]
            XCTAssertEqual(lists.flatMap { $0 }.map(\.rootID), [selected.rootID])
            XCTAssertEqual(board.liveCard(rootID: selected.rootID), selected)
            detail.observeStreamState()
            XCTAssertEqual(detail.rootID, selected.rootID)
            guard case .visible(let presentation) = detail.presentation else {
                return XCTFail("The open detail must continue showing merge progress")
            }
            switch presentation.statusBanner {
            case .inProgress(_, let text), .droppedOut(_, let text), .merged(_, let text):
                XCTAssertEqual(text, selected.merge.detail)
            case nil: XCTFail("Missing live merge explanation")
            }
            XCTAssertEqual(board.mergingCards.isEmpty, state == .droppedOut)
        }
        board.selectProduct("beta")
        XCTAssertTrue(board.mergingCards.isEmpty)
        XCTAssertNil(board.liveCard(rootID: selected.rootID))
        XCTAssertFalse(board.hasMergeStatus)
    }

    func testMergingSortsAcrossSectionsAndNoDataFallsBack() async throws {
        let (frames, continuation) = AsyncStream<Boss_Client_V1_NavigatorFrame>.makeStream()
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: MergingTransport(frames: frames))
        board.selectProduct("alpha")
        board.activate()
        defer { continuation.finish(); board.stop() }
        var queued = card(section: .ready, state: .inQueue)
        queued.rootID = "queued"
        queued.sortKey = "0001"
        var repair = card(section: .working, state: .waiting)
        repair.rootID = "repair"
        repair.sortKey = "0010"
        var legacy = card(section: .ready, state: .none)
        legacy.clearMerge()
        var snapshot = Boss_Client_V1_NavigatorSnapshot()
        snapshot.cards = [repair, legacy, queued]
        var frame = Boss_Client_V1_NavigatorFrame()
        frame.cursor.epochID = "sort"
        frame.cursor.seq = 1
        frame.body = .snapshot(snapshot)
        continuation.yield(frame)
        try await wait { board.mergingCards.count == 2 }
        XCTAssertEqual(board.mergingCards.map(\.rootID), ["queued", "repair"])
        XCTAssertEqual(board.readyCards, [legacy])
        XCTAssertTrue(board.workingCards.isEmpty)
        XCTAssertTrue(board.hasMergeStatus)
        snapshot.cards = [legacy]
        frame.cursor.seq = 2
        frame.body = .snapshot(snapshot)
        continuation.yield(frame)
        try await wait { board.mergingCards.isEmpty }
        XCTAssertFalse(board.hasMergeStatus)
        XCTAssertEqual(board.readyCards, [legacy])
    }

    func testEmptyProductDistinguishesMergeSupport() async throws {
        for supported in [false, true] {
            let (frames, continuation) = AsyncStream<Boss_Client_V1_NavigatorFrame>.makeStream()
            let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: MergingTransport(frames: frames, supportsMerge: supported))
            board.selectProduct("empty")
            board.activate()
            var frame = Boss_Client_V1_NavigatorFrame()
            frame.cursor.epochID = "empty"
            frame.cursor.seq = 1
            frame.body = .snapshot(Boss_Client_V1_NavigatorSnapshot())
            continuation.yield(frame)
            try await wait { board.store?.projection.epochID == "empty" }
            XCTAssertEqual(board.hasMergeStatus, supported)
            XCTAssertTrue(board.mergingCards.isEmpty)
            continuation.finish()
            board.stop()
        }
    }

    private func card(section: Boss_Client_V1_NavigatorSection, state: Boss_Client_V1_MergeState) -> Boss_Client_V1_NavigatorCard {
        var card = Boss_Client_V1_NavigatorCard()
        card.rootID = "root"
        card.productID = "alpha"
        card.section = section
        card.merge.state = state
        return card
    }

    private func wait(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(3)
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(condition())
    }
}
