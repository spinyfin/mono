import Combine
import Foundation

/// Everything the navigator list derives from the model,
/// as one value. `WorkNavigatorList` renders from this behind a
/// `WorkPresentationValue`, so a model publish that leaves it unchanged (a
/// worker live-status tick, an unrelated notice) never re-evaluates the list.
struct NavigatorChromeValue: Equatable {
    let isConnected: Bool
    let compatibilityMessage: String?
    let scopeKey: String
    let list: NavigatorSnapshot
    let collapsed: Set<NavigatorSection>
    let selectedRootID: String?
    let revealGeneration: UUID
    let isSearchActive: Bool
    let searchText: String
    let historyPaging: DoneHistoryPagingValue?
    let attentionItems: [WorkAttentionItem]

    var sections: [NavigatorSectionRows] { list.sections }
    var projectNames: [String: String] { list.projectNames }

    /// SwiftUI also runs this on values captured by view closures, so it stays
    /// independent of the task count: cheap scalars first, and the rows by
    /// their snapshot revision alone.
    static func == (lhs: Self, rhs: Self) -> Bool {
        NavigatorWorkCounters.shared.record(.chromeComparison)
        return lhs.selectedRootID == rhs.selectedRootID && lhs.revealGeneration == rhs.revealGeneration
            && lhs.list == rhs.list && lhs.isSearchActive == rhs.isSearchActive && lhs.searchText == rhs.searchText
            && lhs.isConnected == rhs.isConnected && lhs.scopeKey == rhs.scopeKey
            && lhs.compatibilityMessage == rhs.compatibilityMessage && lhs.collapsed == rhs.collapsed
            && lhs.historyPaging == rhs.historyPaging && lhs.attentionItems == rhs.attentionItems
    }

    @MainActor
    init(model: ChatViewModel) {
        isConnected = model.isConnected
        compatibilityMessage = model.navigatorCompatibilityMessage
        scopeKey = model.navigatorScopeKey
        list = model.navigatorSnapshot
        collapsed = model.navigatorCollapsed
        selectedRootID = model.navigator.selectedRootID
        revealGeneration = model.navigator.revealGeneration
        attentionItems = model.selectedProductOpenAttentionItems
        isSearchActive = model.isWorkSearchActive
        searchText = model.workSearchText
        let history = model.doneHistory
        historyPaging = model.usesPagedDoneHistory ? DoneHistoryPagingValue(
            loaded: history.loaded, loading: history.loading, error: history.error, page: history.previous.count + 1,
            count: history.rootIDs.count, hasOlder: history.nextCursor != nil,
            hasNewer: !history.previous.isEmpty, revealed: history.revealID != nil) : nil
    }
}

/// What the main-area pane reads; kept apart from the list's value so list
/// changes never re-evaluate the pane.
struct NavigatorPaneValue: Equatable {
    let isConnected: Bool
    let compatibilityMessage: String?
    let scopeKey: String

    @MainActor
    init(model: ChatViewModel) {
        isConnected = model.isConnected
        compatibilityMessage = model.navigatorCompatibilityMessage
        scopeKey = model.navigatorScopeKey
    }
}

/// Per-row presentation state for a mounted navigator row: its live "worker is
/// working" bit plus any red (`needsHumanAttention`) status icons derived from
/// `WorkCardStatus.build`. Each row observes only this state (never the whole
/// app model or `LiveWorkerStateStore`), and values publish only on change.
@MainActor
final class NavigatorRowLiveState: ObservableObject {
    @Published private(set) var isWorkerActive = false
    @Published private(set) var attentionStatuses: [WorkCardStatus] = []
    private var row: NavigatorRow
    private weak var model: ChatViewModel?
    /// Non-observing handle for popover action dispatch.
    var actionModel: ChatViewModel? { model }
    private var subscription: AnyCancellable?
    private var lastLiveState: WorkerLiveState?
    private var lastAttached: [WorkerLiveState] = []
    private var lastWorkerCheck: LiveWorkerStateStore.CheckState?

    init(model: ChatViewModel, row: NavigatorRow) {
        self.model = model
        self.row = row
        refresh(mode: .data)
        subscription = model.presentationUpdates.cards.sink { [weak self, weak model] mode in
            guard let self, let model else { return }
            if mode == .data, let changed = model.presentationUpdates.changedCardIDs, !changed.contains(self.row.id) {
                return
            }
            self.refresh(mode: mode)
        }
    }

    func setRow(_ row: NavigatorRow) {
        self.row = row
        refresh(mode: .data)
    }

    private func refresh(mode: WorkPresentationUpdates.CardRefreshMode) {
        guard let model else { return }
        let task = model.task(withID: row.id) ?? row.task
        if mode == .clockTick
            && task.prURL == nil
            && model.recentlyClearedCIPRs.isEmpty {
            return
        }
        let nextActive = NavigatorRowPresentation.isWorkerActive(row: row, liveStates: model.liveWorkerStates.byRunID)
        // Unrelated live-only ticks must not call attachedWorkersForStatus.
        // Own live/check/activity cover this row's worker; reviewers and
        // revision-chain tasks are the only other live sources that can
        // attach. Consult those sources here so a newly arrived reviewer
        // still takes the full path.
        if mode == .liveOnly, liveOnlyAttachedScanIsUnchanged(task: task, model: model, nextActive: nextActive) {
            return
        }
        let column = task.boardColumn
        let resolved = model.attachedWorkersForStatus(for: task, column: column)
        if mode == .liveOnly
            && nextActive == isWorkerActive
            && resolved.live == lastLiveState
            && resolved.attached == lastAttached
            && resolved.check == lastWorkerCheck {
            return
        }
        lastLiveState = resolved.live
        lastAttached = resolved.attached
        lastWorkerCheck = resolved.check
        let nextAttention = model.workCardStatuses(
            for: task,
            column: column,
            liveState: resolved.live,
            attachedWorkers: resolved.attached,
            workerCheck: resolved.check
        ).filter(\.needsHumanAttention)
        if nextActive != isWorkerActive { isWorkerActive = nextActive }
        if nextAttention != attentionStatuses { attentionStatuses = nextAttention }
    }

    /// True when a live-only tick cannot change this row's attached workers
    /// or published activity bit, so `attachedWorkersForStatus` is wasted.
    private func liveOnlyAttachedScanIsUnchanged(
        task: WorkTask, model: ChatViewModel, nextActive: Bool
    ) -> Bool {
        let live = model.workerLiveState(forTaskID: row.id)
        let check = (live ?? lastLiveState).flatMap { model.liveWorkerStates.checksByRunID[$0.runId] }
        guard live == lastLiveState, check == lastWorkerCheck, nextActive == isWorkerActive else {
            return false
        }
        if !WorkBoardSectionItemsView.reviewWorkers(
            for: task, index: model.presentationUpdates.reviewersByPR
        ).isEmpty {
            return false
        }
        if !model.inReviewRevisions(forParentTaskID: row.id).isEmpty
            || !model.activeRevisions(forParentID: row.id).isEmpty {
            return false
        }
        return lastAttached.isEmpty
            || (lastAttached.count == 1 && lastAttached[0].runId == live?.runId)
    }
}
