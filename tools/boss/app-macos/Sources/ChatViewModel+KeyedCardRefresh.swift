import Foundation

/// A task as another task's `originTaskShortId` names it.
struct OriginKey: Hashable {
    let productID: String
    let shortID: Int
}

/// The fields of one task that other cards read for board-wide decisions:
/// PR-link labels (`ambiguousVisibleRepoNames`), the repo chip mode
/// (`workBoardRepoMode`) and origin links. When one of them changes, any card
/// can render differently, so the refresh is not keyed.
struct BoardWideCardInputs: Equatable {
    let prURL: String?
    let repoRemoteURL: String?
    let originPrNumber: Int?
    let originTaskShortId: Int?

    /// A task that is absent reads the same as one with none of these set.
    init(_ task: WorkTask?) {
        prURL = task?.prURL
        repoRemoteURL = task?.repoRemoteURL
        originPrNumber = task?.originPrNumber
        originTaskShortId = task?.originTaskShortId
    }
}

/// How the card of one work item can depend on another work item. Every
/// relation a card snapshot reads is covered here, so a keyed refresh reaches
/// each card whose content a changed item can alter:
/// - revisions and their parents: the parent card rolls its revisions up, and a
///   revision card shows its parent's short id and gates on its revision chain
///   (ancestors and descendants through `parentTaskId`, and the navigator root);
/// - prerequisites: a dependent shows its prerequisites' titles and status;
/// - origin: a card links to the item its `originTaskShortId` names;
/// - AI review findings: a card describes the fix item it points at.
/// Deferred-scope follow-ups are resolved by the model, which owns that index.
struct CardRelationIndex {
    private(set) var byID: [String: WorkTask] = [:]
    private var childrenByParentID: [String: [String]] = [:]
    private var dependentsByPrerequisiteID: [String: [String]] = [:]
    private var idsByOriginKey: [OriginKey: [String]] = [:]
    private var idsByFindingsRevisionID: [String: [String]] = [:]

    init(items: [WorkTask], edges: [WorkItemDependency]) {
        byID.reserveCapacity(items.count)
        for task in items where byID[task.id] == nil {
            byID[task.id] = task
            if let parentID = task.parentTaskId, !parentID.isEmpty {
                childrenByParentID[parentID, default: []].append(task.id)
            }
            if let shortID = task.originTaskShortId {
                idsByOriginKey[OriginKey(productID: task.productID, shortID: shortID), default: []].append(task.id)
            }
            if let revisionID = task.aiReviewFindingsRevisionId {
                idsByFindingsRevisionID[revisionID, default: []].append(task.id)
            }
        }
        for edge in edges {
            dependentsByPrerequisiteID[edge.prerequisiteID, default: []].append(edge.dependentID)
        }
    }

    /// `changed` plus every card that reads one of them. `previous` holds the
    /// earlier version of changed items, whose old parent and old short id
    /// named cards that must also notice the change.
    func cardsAffected(by changed: Set<String>, previous: [String: WorkTask]) -> Set<String> {
        var affected = changed
        func insertAncestors(startingAt parentID: String?) {
            var next = parentID
            var hops = 0
            // Same 20-hop guard as the revision chain walk.
            while let id = next, !id.isEmpty, hops < 20 {
                affected.insert(id)
                next = byID[id]?.parentTaskId
                hops += 1
            }
        }
        var descendantStack = Array(changed)
        var descendants = Set<String>()
        while let id = descendantStack.popLast() {
            for child in childrenByParentID[id] ?? [] where descendants.insert(child).inserted {
                affected.insert(child)
                descendantStack.append(child)
            }
        }
        for id in changed {
            for version in [byID[id], previous[id]].compactMap({ $0 }) {
                insertAncestors(startingAt: version.parentTaskId)
                if let root = version.navigator?.rootTaskId, !root.isEmpty { affected.insert(root) }
                if let shortID = version.shortID {
                    affected.formUnion(idsByOriginKey[OriginKey(productID: version.productID, shortID: shortID)] ?? [])
                }
            }
            affected.formUnion(dependentsByPrerequisiteID[id] ?? [])
            affected.formUnion(idsByFindingsRevisionID[id] ?? [])
        }
        return affected
    }
}

/// What one engine update changed on one product's board, from the moment the
/// update starts applying until it finishes. While it is the model's current
/// scope, every unkeyed "work data changed" signal is held back (see
/// `WorkPresentationUpdates.workDataChanged`) and replaced, when the update
/// finishes, by a refresh of just the affected cards.
@MainActor
final class KeyedCardRefresh {
    enum Prior {
        case absent
        case present(WorkTask)

        var task: WorkTask? {
            if case .present(let task) = self { return task }
            return nil
        }
    }

    let productID: String
    private(set) var changedIDs: Set<String>
    private(set) var priorByID: [String: Prior] = [:]
    /// A derived cache was dropped while the update applied.
    var invalidated = false
    /// Something happened that the id set cannot describe.
    var escalated = false

    /// The board as it was when the update started applying, for the checks
    /// that compare it with the board the update produced.
    private let priorTasks: [String: WorkTask]
    private let priorDependencies: [String: [WorkItemDependency]]
    private let priorAmbiguousRepoNames: Set<String>
    private let priorRepoMode: WorkBoardRepoMode

    init(productID: String, changedIDs: Set<String>, model: ChatViewModel) {
        self.productID = productID
        self.changedIDs = changedIDs
        priorTasks = model.taskIndexByID
            ?? Dictionary(model.boardItems(productID: productID).map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        priorDependencies = model.dependenciesByProductID
        priorAmbiguousRepoNames = model.ambiguousVisibleRepoNames
        priorRepoMode = model.workBoardRepoMode
    }

    /// `previous` is the item as the board held it before this update, `nil`
    /// when the update adds it.
    func noteTransition(_ id: String, previous: WorkTask?) {
        changedIDs.insert(id)
        guard priorByID[id] == nil else { return }
        priorByID[id] = previous.map(Prior.present) ?? .absent
    }

    func noteDependencyChange(prior: [WorkItemDependency], next: [WorkItemDependency]) {
        for edge in Set(prior).symmetricDifference(Set(next)) {
            changedIDs.insert(edge.dependentID)
            changedIDs.insert(edge.prerequisiteID)
        }
    }

    /// Compares the visible-item derived inputs with the start of the update.
    /// Caches the update dropped are recomputed to compare and dropped again, so
    /// they stay lazy until a card reads them.
    private func boardLabelInputsChanged(in model: ChatViewModel) -> Bool {
        let namesWereDropped = model.cachedAmbiguousRepoNames == nil
        let modeWasDropped = model.cachedWorkBoardRepoMode == nil
        defer {
            if namesWereDropped { model.cachedAmbiguousRepoNames = nil }
            if modeWasDropped { model.cachedWorkBoardRepoMode = nil }
        }
        return model.ambiguousVisibleRepoNames != priorAmbiguousRepoNames || model.workBoardRepoMode != priorRepoMode
    }

    /// The follow-up lookup the cards read, built from the same task index and
    /// dependencies without populating the model's cached copy.
    private func currentDeferredIndex(in model: ChatViewModel) -> DeferredWorkIndex {
        if model.taskIndexByID == nil { model.rebuildTaskIndex() }
        return DeferredWorkIndex(tasks: model.taskIndexByID ?? [:], dependencies: model.dependenciesByProductID)
    }

    /// The cards to refresh, or `nil` when every card must refresh.
    func affectedCards(in model: ChatViewModel) -> Set<String>? {
        if escalated { return nil }
        guard !changedIDs.isEmpty else { return [] }
        // Repo chips and PR-link labels read which items are visible.
        if boardLabelInputsChanged(in: model) { return nil }
        // Done references resolve revision chains through hidden Done rows, so a
        // changed reference reaches the cards that read it.
        let index = CardRelationIndex(
            items: model.boardItems(productID: productID)
                + Array((model.doneReferencesByProductID[productID] ?? [:]).values),
            edges: model.dependenciesByProductID[productID] ?? [])
        for (id, prior) in priorByID
        where BoardWideCardInputs(prior.task) != BoardWideCardInputs(index.byID[id]) {
            return nil
        }
        var previous: [String: WorkTask] = [:]
        for (id, prior) in priorByID { previous[id] = prior.task }
        var affected = index.cardsAffected(by: changedIDs, previous: previous)
        // A follow-up is listed on every card of its origin's family, before and
        // after the update. The current lookup is the one the cards read; the
        // prior one is built at most once, from the board as it was.
        var deferredIndexes: [DeferredWorkIndex]?
        for id in changedIDs {
            let versions = [index.byID[id], previous[id]].compactMap { $0 }
            guard versions.contains(where: DeferredWorkIndex.isDeferredScopeFollowup) else { continue }
            let indexes = deferredIndexes ?? [
                DeferredWorkIndex(tasks: priorTasks, dependencies: priorDependencies),
                currentDeferredIndex(in: model),
            ]
            deferredIndexes = indexes
            for deferred in indexes {
                // A follow-up whose origin does not resolve is listed on no card.
                guard let originID = deferred.originByFollowupID[id] else { continue }
                let root = deferred.rootByTaskID[originID] ?? originID
                for (taskID, taskRoot) in deferred.rootByTaskID where taskRoot == root { affected.insert(taskID) }
                affected.insert(root)
            }
        }
        return affected
    }
}

extension ChatViewModel {
    /// Every task, chore and revision the board holds for one product.
    func boardItems(productID: String) -> [WorkTask] {
        var projectIDs = trackedProjectIDsByProductID[productID] ?? []
        for project in projectsByProductID[productID] ?? [] { projectIDs.insert(project.id) }
        return projectIDs.flatMap { tasksByProjectID[$0] ?? [] }
            + (choresByProductID[productID] ?? [])
            + (productLevelRevisionsByProductID[productID] ?? [])
            + (productLevelTasksByProductID[productID] ?? [])
    }

    /// Start keying the card refresh for an update to `productID`, or `nil`
    /// when the update must refresh every card: the flag is off, the update
    /// does not say what changed (a full snapshot), or another keyed update is
    /// already applying.
    func beginKeyedCardRefresh(productID: String, changedIDs: Set<String>?) -> KeyedCardRefresh? {
        guard keyedCardRefreshEnabled, let changedIDs else { return nil }
        if let outer = keyedCardRefresh {
            outer.escalated = true
            return nil
        }
        let scope = KeyedCardRefresh(productID: productID, changedIDs: changedIDs, model: self)
        keyedCardRefresh = scope
        return scope
    }

    func finishKeyedCardRefresh(_ scope: KeyedCardRefresh?) {
        guard let scope else { return }
        keyedCardRefresh = nil
        guard scope.invalidated || !scope.changedIDs.isEmpty else { return }
        if let affected = scope.affectedCards(in: self) {
            presentationUpdates.workDataChanged(taskIDs: affected)
        } else {
            presentationUpdates.workDataChanged(source: "keyed refresh escalated")
        }
    }

    // MARK: - Origin lookup

    /// Id of the live item an origin reference names. Built from the task index
    /// on first use; when two items share a short id the lowest id wins.
    private var liveOriginTaskIDs: [OriginKey: String] {
        if let cachedOriginTaskIDs { return cachedOriginTaskIDs }
        var index: [OriginKey: String] = [:]
        for task in (taskIndexByID ?? [:]).values {
            guard let shortID = task.shortID else { continue }
            let key = OriginKey(productID: task.productID, shortID: shortID)
            if let existing = index[key], existing < task.id { continue }
            index[key] = task.id
        }
        cachedOriginTaskIDs = index
        return index
    }

    func liveOriginTask(productID: String, shortID: Int) -> WorkTask? {
        if taskIndexByID == nil { rebuildTaskIndex() }
        guard let id = liveOriginTaskIDs[OriginKey(productID: productID, shortID: shortID)] else { return nil }
        return taskIndexByID?[id]
    }
}
