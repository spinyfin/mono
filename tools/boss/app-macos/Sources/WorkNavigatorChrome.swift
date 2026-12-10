import Combine
import Foundation

/// Everything the navigator list and its scope picker derive from the model,
/// as one value. `WorkNavigatorView` renders from this behind a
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
    let scopeSelection: String
    let selectedProductName: String?
    let visibleProjectCount: Int
    let projects: [WorkProject]
    let selectedProject: WorkProject?
    let projectAttentionCount: Int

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
            && lhs.scopeSelection == rhs.scopeSelection && lhs.visibleProjectCount == rhs.visibleProjectCount
            && lhs.projectAttentionCount == rhs.projectAttentionCount
            && lhs.compatibilityMessage == rhs.compatibilityMessage
            && lhs.selectedProductName == rhs.selectedProductName && lhs.collapsed == rhs.collapsed
            && lhs.projects == rhs.projects && lhs.selectedProject == rhs.selectedProject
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
        isSearchActive = model.isWorkSearchActive
        searchText = model.workSearchText
        let visible = model.visibleSelectedProjectFilterIDs
        if model.filterToChoresOnly {
            scopeSelection = "unprojected"
        } else if visible.count > 1 {
            scopeSelection = "multiple"
        } else {
            scopeSelection = visible.first ?? ""
        }
        selectedProductName = model.selectedProduct?.name
        visibleProjectCount = visible.count
        projects = model.projectsForSelectedProduct
        selectedProject = model.selectedProject
        projectAttentionCount = model.navigatorProjectAttentionCount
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
            && model.recentlyClearedCIPRs.isEmpty
            && model.recentlyClearedConflictPRs.isEmpty {
            return
        }
        let nextActive = row.projection.knownSection == .working
            && NavigatorRowPresentation.isWorkerActive(row: row, liveStates: model.liveWorkerStates.byRunID)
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
}
