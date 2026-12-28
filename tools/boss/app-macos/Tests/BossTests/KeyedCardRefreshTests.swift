import Combine
import XCTest
@testable import Boss

/// An engine update must rebuild the board cards it changed, and the cards that
/// read them, not every mounted card. Each scenario mounts a board of 60 real
/// `WorkCardRenderState`s and counts card rebuilds with the same counter the
/// app reports (`NavigatorWork.cardRefresh`).
@MainActor
final class KeyedCardRefreshTests: XCTestCase {
    private static let cardCount = 60

    private let product = WorkProduct(id: "product", name: "Product", slug: "product", description: "",
        repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")

    private struct Board {
        let model: ChatViewModel
        var chores: [WorkTask]
        var tasks: [WorkTask]
        var dependencies: [WorkItemDependency]
        let cards: [String: WorkCardRenderState]
        var sequence: UInt64 = 1
    }

    private struct Outcome {
        /// Card snapshots rebuilt by the update.
        let rebuilds: Int
        /// The ids the presentation layer was told changed; `nil` means every card.
        let affected: Set<String>?
        /// Causes that asked every card to refresh during the update.
        let fullRefreshCauses: [String]
    }

    private func item(_ id: String, kind: String = "chore", name: String? = nil) -> WorkTask {
        WorkTask(id: id, productID: "product", projectID: nil, kind: kind, name: name ?? id,
            description: "", status: "todo", priority: "medium", ordinal: nil, prURL: nil, deletedAt: nil,
            createdAt: "", updatedAt: "")
    }

    private func chore(_ index: Int) -> WorkTask {
        item("card-\(index)", name: "Card \(index)")
    }

    private func makeBoard(
        chores: [WorkTask]? = nil, tasks: [WorkTask] = [], dependencies: [WorkItemDependency] = [],
        keyedRefresh: Bool = true, connected: Bool = false, configure: (ChatViewModel) -> Void = { _ in }
    ) -> Board {
        let chores = chores ?? (0..<Self.cardCount).map(chore)
        let model = ChatViewModel(socketPath: "/tmp/boss-keyed-refresh-\(UUID().uuidString).sock")
        model.products = [product]
        model.selectedWorkProductID = "product"
        model.navigator.mode = .kanban
        if connected {
            model.isConnected = true
            model.engine.simulateConnectedForTesting = true
            model.outboundRecorder = { _ in }
        }
        configure(model)
        if !keyedRefresh {
            model.featureFlags = [FeatureFlag(name: "keyed_card_refresh", description: "", category: "board",
                defaultEnabled: true, enabled: false, capabilityPresent: nil)]
        }
        model.applyEventForTest(.workTree(product: product, projects: [], tasks: tasks, chores: chores,
            taskRuntimes: [], dependencies: dependencies, ideas: []))
        var cards: [String: WorkCardRenderState] = [:]
        for task in tasks + chores {
            cards[task.id] = WorkCardRenderState(model: model, id: task.id, column: task.boardColumn, style: .classic)
        }
        model.presentationUpdates.flush()
        return Board(model: model, chores: chores, tasks: tasks, dependencies: dependencies, cards: cards)
    }

    private func measure(_ board: Board, _ update: () -> Void) -> Outcome {
        let updates = board.model.presentationUpdates
        let causesBefore = updates.fullRefreshSources
        var affected: [Set<String>?] = []
        let subscription = updates.cards.sink { mode in
            if mode == .data { affected.append(updates.changedCardIDs) }
        }
        _ = NavigatorWorkCounters.shared.drain()
        update()
        updates.flush()
        let rebuilds = NavigatorWorkCounters.shared.drain()[.cardRefresh, default: 0]
        subscription.cancel()
        let causes = updates.fullRefreshSources.filter { $0.value > causesBefore[$0.key, default: 0] }.map(\.key)
        return Outcome(rebuilds: rebuilds, affected: affected.last ?? [], fullRefreshCauses: causes.sorted())
    }

    /// A work-tree delta: the whole product tree plus the ids the delta changed.
    private func applyDelta(
        _ board: inout Board, changed: Set<String>?, doneSummaryTotal: Int? = nil, doneReferences: [WorkTask] = [],
        alongside: (ChatViewModel) -> Void = { _ in }
    ) -> Outcome {
        board.sequence += 1
        let snapshot = board
        var done = WorkDoneMetadata(deltaSequence: snapshot.sequence, deltaBaseSequence: snapshot.sequence - 1,
                                    changedItemIDs: changed)
        if let doneSummaryTotal {
            done.selection = WorkDoneSelection()
            done.summaries = [WorkDoneSummary(["id": "today", "expanded": true, "total_count": doneSummaryTotal])!]
        }
        done.references = doneReferences
        let metadata = done
        return measure(snapshot) {
            snapshot.model.applyEventForTest(.workTree(
                product: product, projects: [], tasks: snapshot.tasks, chores: snapshot.chores,
                taskRuntimes: [], dependencies: snapshot.dependencies, ideas: [], doneMetadata: metadata))
            alongside(snapshot.model)
        }
    }

    // MARK: - What triggered full refreshes

    func testSingleItemDeltaRebuildsOnlyThatCard() {
        var board = makeBoard()
        board.chores[7].status = "active"
        let outcome = applyDelta(&board, changed: ["card-7"])
        print("KEYED_CARD_REFRESH path=work_tree_delta cards=\(Self.cardCount) keyed=on rebuilds=\(outcome.rebuilds)")
        XCTAssertEqual(outcome.rebuilds, 1)
        XCTAssertEqual(outcome.affected, ["card-7"])
        XCTAssertEqual(outcome.fullRefreshCauses, [])
        XCTAssertEqual(board.cards["card-7"]?.value?.task.status, "active")
    }

    func testFlagOffRestoresTheFullRefreshAndNamesItsCause() {
        var board = makeBoard(keyedRefresh: false)
        board.chores[7].status = "active"
        let outcome = applyDelta(&board, changed: ["card-7"])
        print("KEYED_CARD_REFRESH path=work_tree_delta cards=\(Self.cardCount) keyed=off rebuilds=\(outcome.rebuilds)")
        XCTAssertEqual(outcome.rebuilds, Self.cardCount)
        XCTAssertNil(outcome.affected)
        // The unkeyed signal comes from dropping the derived caches while the
        // buckets are rewritten, not from a published field.
        XCTAssertTrue(outcome.fullRefreshCauses.contains { $0.contains("applyWorkTreeBuckets") },
                      "causes: \(outcome.fullRefreshCauses)")
        XCTAssertEqual(board.cards["card-7"]?.value?.task.status, "active")
    }

    func testFullSnapshotStillRefreshesEveryCard() {
        var board = makeBoard()
        board.chores[7].status = "active"
        let outcome = applyDelta(&board, changed: nil)
        XCTAssertEqual(outcome.rebuilds, Self.cardCount)
        XCTAssertNil(outcome.affected)
        XCTAssertEqual(board.cards["card-7"]?.value?.task.status, "active")
    }

    func testSingleItemUpdateReplyRebuildsOnlyThatCardWhenKeyed() {
        for keyed in [true, false] {
            let board = makeBoard(keyedRefresh: keyed)
            var updated = board.chores[7]
            updated.status = "active"
            let outcome = measure(board) { board.model.applyEventForTest(.workItemUpdated(item: .chore(updated))) }
            print("KEYED_CARD_REFRESH path=work_item_updated cards=\(Self.cardCount) keyed=\(keyed ? "on" : "off") rebuilds=\(outcome.rebuilds)")
            XCTAssertEqual(outcome.rebuilds, keyed ? 1 : Self.cardCount, "keyed=\(keyed)")
            XCTAssertEqual(board.cards["card-7"]?.value?.task.status, "active")
        }
    }

    // MARK: - Dependent cards still update

    func testPrerequisiteChangeRefreshesItsDependent() {
        var chores = (0..<Self.cardCount).map(chore)
        chores[10].status = "blocked"
        let edge = WorkItemDependency(dependentID: "card-10", prerequisiteID: "card-3", relation: "blocks")
        var board = makeBoard(chores: chores, dependencies: [edge])
        XCTAssertEqual(board.cards["card-10"]?.value?.snapshot.blockedBy, "Card 3")
        board.chores[3].name = "Card 3, renamed"
        let outcome = applyDelta(&board, changed: ["card-3"])
        XCTAssertEqual(outcome.affected, ["card-3", "card-10"])
        XCTAssertEqual(outcome.rebuilds, 2)
        XCTAssertEqual(board.cards["card-10"]?.value?.snapshot.blockedBy, "Card 3, renamed")
    }

    func testRewiringAPrerequisiteRefreshesBothEnds() {
        var chores = (0..<Self.cardCount).map(chore)
        chores[10].status = "blocked"
        let first = WorkItemDependency(dependentID: "card-10", prerequisiteID: "card-3", relation: "blocks")
        let second = WorkItemDependency(dependentID: "card-10", prerequisiteID: "card-4", relation: "blocks")
        var board = makeBoard(chores: chores, dependencies: [first])
        board.dependencies = [second]
        let outcome = applyDelta(&board, changed: [])
        XCTAssertEqual(outcome.affected, ["card-3", "card-4", "card-10"])
        XCTAssertEqual(board.cards["card-10"]?.value?.snapshot.blockedBy, "Card 4")
    }

    func testRevisionChangeRefreshesItsParentCard() {
        var revision = item("revision", kind: "revision", name: "Address findings")
        revision.parentTaskId = "card-4"
        revision.boardFoldedRevision = true
        revision.revisionSeq = 1
        var board = makeBoard(tasks: [revision])
        XCTAssertEqual(board.cards["card-4"]?.value?.snapshot.inReviewRevisions.map(\.name), ["Address findings"])
        board.tasks[0].name = "Address new findings"
        let outcome = applyDelta(&board, changed: ["revision"])
        XCTAssertEqual(outcome.affected, ["revision", "card-4"])
        XCTAssertEqual(outcome.rebuilds, 2)
        XCTAssertEqual(board.cards["card-4"]?.value?.snapshot.inReviewRevisions.map(\.name), ["Address new findings"])
    }

    func testChangeToAFieldOtherCardsLabelThemWithRefreshesEveryCard() {
        var board = makeBoard()
        board.chores[5].prURL = "https://github.com/acme/widgets/pull/9"
        let outcome = applyDelta(&board, changed: ["card-5"])
        XCTAssertNil(outcome.affected)
        XCTAssertEqual(outcome.rebuilds, Self.cardCount)
    }

    // MARK: - Signals raised before the keyed scope opens

    func testConnectedDeltaWithAnAutomationCardAndItsListReplyRebuildsOnlyTheChangedCard() {
        var chores = (0..<Self.cardCount).map(chore)
        chores[3].sourceAutomationId = "automation"
        var board = makeBoard(chores: chores, connected: true)
        let reply = EngineEvent.automationsList(productID: "product", automations: [], openTaskCounts: [:])
        // The first reply names the automations; later ones repeat the same list.
        board.model.applyEventForTest(reply)
        board.model.presentationUpdates.flush()
        board.chores[7].status = "active"
        let outcome = applyDelta(&board, changed: ["card-7"]) { $0.applyEventForTest(reply) }
        XCTAssertEqual(outcome.rebuilds, 1)
        XCTAssertEqual(outcome.affected, ["card-7"])
        XCTAssertEqual(outcome.fullRefreshCauses, [])
        XCTAssertEqual(board.model.automationsFetchStateByProductID["product"], .loaded)
        XCTAssertTrue(board.model.automationsProvenanceFetchInFlight.isEmpty)
    }

    func testAutomationRefetchKeepsALoadedProductLoadedAndCoalescesRequests() {
        var chores = (0..<Self.cardCount).map(chore)
        chores[3].sourceAutomationId = "automation"
        let board = makeBoard(chores: chores, connected: true)
        let model = board.model
        model.applyEventForTest(.automationsList(productID: "product", automations: [], openTaskCounts: [:]))
        model.refreshAutomationProvenance(for: [chores[3]], productID: "product")
        XCTAssertEqual(model.automationsFetchStateByProductID["product"], .loaded)
        XCTAssertEqual(model.automationsProvenanceFetchInFlight, ["product"])
        model.applyEventForTest(.disconnected)
        XCTAssertTrue(model.automationsProvenanceFetchInFlight.isEmpty)
    }

    func testAnItemLandingInDoneChangesTheSummariesWithoutRefreshingEveryCard() {
        var board = makeBoard(connected: true)
        board.chores[7].status = "done"
        let outcome = applyDelta(&board, changed: ["card-7"], doneSummaryTotal: 1)
        XCTAssertEqual(outcome.rebuilds, 1)
        XCTAssertEqual(outcome.affected, ["card-7"])
        XCTAssertEqual(outcome.fullRefreshCauses, [])
        XCTAssertEqual(board.model.doneMetadataByProductID["product"]?.summaries.first?.total, 1)
    }

    func testAChangedDoneReferenceRefreshesTheRevisionParentThatReadsIt() {
        var board = makeBoard(connected: true)
        var reference = item("done-revision", kind: "revision", name: "Done revision")
        reference.parentTaskId = "card-9"
        reference.status = "done"
        _ = applyDelta(&board, changed: [], doneSummaryTotal: 1, doneReferences: [reference])
        reference.name = "Done revision, renamed"
        let outcome = applyDelta(&board, changed: ["card-7"], doneSummaryTotal: 1, doneReferences: [reference])
        XCTAssertEqual(outcome.affected, ["card-7", "done-revision", "card-9"])
        XCTAssertEqual(outcome.rebuilds, 2)
        XCTAssertEqual(outcome.fullRefreshCauses, [])
    }

    // MARK: - Board-wide labels

    func testHidingOneOfTwoSameNamedReposRelabelsTheRemainingCard() {
        var chores = (0..<Self.cardCount).map(chore)
        for (index, org) in [(1, "acme"), (2, "other")] {
            chores[index].status = "blocked"
            chores[index].prURL = "https://github.com/\(org)/widgets/pull/\(index)"
        }
        var board = makeBoard(chores: chores) { $0.showBlockedOnly = true }
        XCTAssertEqual(board.cards["card-1"]?.value?.snapshot.ambiguousRepoNames, ["widgets"])
        board.chores[2].status = "todo"
        let outcome = applyDelta(&board, changed: ["card-2"])
        XCTAssertEqual(board.cards["card-1"]?.value?.snapshot.ambiguousRepoNames, [])
        XCTAssertNil(outcome.affected)
    }

    // MARK: - Deferred follow-ups

    private func followupBoard(createdVia: String) -> Board {
        var chores = (0..<Self.cardCount).map(chore)
        for index in [1, 2] { chores[index].parentTaskId = "card-0" }
        var followup = chores[5]
        followup.createdVia = createdVia
        chores[5] = followup
        return makeBoard(chores: chores)
    }

    private func listedFollowups(_ board: Board, _ id: String) -> [String] {
        board.cards[id]?.value?.snapshot.deferredScopeItems.map(\.item.id) ?? []
    }

    func testRewiringAFollowupsOriginRefreshesEverySiblingInTheOldFamily() {
        var board = followupBoard(createdVia: "deferred-scope:card-1:x")
        XCTAssertEqual(listedFollowups(board, "card-2"), ["card-5"])
        board.chores[5].createdVia = "deferred-scope:card-20:x"
        let outcome = applyDelta(&board, changed: ["card-5"])
        XCTAssertEqual(listedFollowups(board, "card-2"), [])
        XCTAssertEqual(listedFollowups(board, "card-20"), ["card-5"])
        XCTAssertEqual(outcome.affected, ["card-5", "card-0", "card-1", "card-2", "card-20"])
    }

    func testUpdatingAFollowupWithNoResolvableOriginRebuildsOnlyThatCard() {
        var board = followupBoard(createdVia: "deferred-scope:missing:x")
        board.chores[5].name = "Renamed follow-up"
        let outcome = applyDelta(&board, changed: ["card-5"])
        XCTAssertEqual(outcome.affected, ["card-5"])
        XCTAssertEqual(outcome.rebuilds, 1)
        XCTAssertEqual(outcome.fullRefreshCauses, [])
    }

    func testRelationIndexNamesEveryCardThatReadsAChangedItem() {
        func make(_ id: String, parent: String? = nil, origin: Int? = nil, findings: String? = nil, short: Int? = nil) -> WorkTask {
            var task = item(id)
            task.parentTaskId = parent
            task.originTaskShortId = origin
            task.aiReviewFindingsRevisionId = findings
            task.shortID = short
            return task
        }
        let items = [
            make("root"), make("child", parent: "root"), make("grandchild", parent: "child"),
            make("dependent"), make("referrer", origin: 7), make("source", short: 7),
            make("reviewed", findings: "fix"), make("fix"), make("unrelated"),
        ]
        let index = CardRelationIndex(items: items, edges: [
            WorkItemDependency(dependentID: "dependent", prerequisiteID: "child", relation: "blocks"),
        ])
        XCTAssertEqual(index.cardsAffected(by: ["child"], previous: [:]),
                       ["child", "root", "grandchild", "dependent"])
        XCTAssertEqual(index.cardsAffected(by: ["source"], previous: [:]), ["source", "referrer"])
        XCTAssertEqual(index.cardsAffected(by: ["fix"], previous: [:]), ["fix", "reviewed"])
        XCTAssertEqual(index.cardsAffected(by: ["unrelated"], previous: [:]), ["unrelated"])
        // The old parent of a moved item also changes.
        XCTAssertEqual(index.cardsAffected(by: ["unrelated"], previous: ["unrelated": make("unrelated", parent: "dependent")]),
                       ["unrelated", "dependent"])
    }

    // MARK: - Indexed lookups

    func testOriginLookupIsIndexedAndStaysCurrent() {
        var older = item("card-00")
        var first = chore(1), second = chore(2)
        first.shortID = 11
        second.shortID = 12
        older.shortID = 12
        var referrer = chore(3)
        referrer.originTaskShortId = 12
        let model = ChatViewModel(socketPath: "/tmp/boss-origin-index-\(UUID().uuidString).sock")
        model.navigator.mode = .kanban
        model.choresByProductID = ["product": [first, second, older, referrer]]
        XCTAssertEqual(model.originTask(for: referrer)?.id, "card-00", "The lowest id wins a short-id tie")
        older.shortID = 99
        model.applyEventForTest(.workItemUpdated(item: .chore(older)))
        XCTAssertEqual(model.originTask(for: referrer)?.id, "card-2")
        second.shortID = 77
        model.applyEventForTest(.workItemUpdated(item: .chore(second)))
        XCTAssertNil(model.originTask(for: referrer))
    }

    func testPagedHistoryFlagIsAValueThatFollowsTheFlagSnapshot() {
        let model = ChatViewModel(socketPath: "/tmp/boss-paged-flag-\(UUID().uuidString).sock")
        XCTAssertTrue(model.pagedDoneHistoryEnabled, "On until the engine reports otherwise")
        model.featureFlags = [FeatureFlag(name: "paged_done_history", description: "", category: "board",
            defaultEnabled: true, enabled: false, capabilityPresent: nil)]
        XCTAssertFalse(model.pagedDoneHistoryEnabled)
        model.applyEventForTest(.featureFlagSet(name: "paged_done_history", enabled: true))
        XCTAssertTrue(model.pagedDoneHistoryEnabled)
        model.featureFlags = []
        XCTAssertTrue(model.pagedDoneHistoryEnabled)
    }
}
