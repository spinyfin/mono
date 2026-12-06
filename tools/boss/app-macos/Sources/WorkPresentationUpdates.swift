import Combine
import Foundation

/// Rendering has a frame-sized trailing edge; engine events still apply in
/// arrival order immediately. One timer serves every mounted board/sidebar row.
@MainActor
final class WorkPresentationUpdates {
    private weak var model: ChatViewModel?
    private(set) var reviewersByPR: [ReviewPRIdentity: [WorkerLiveState]] = [:]
    static let clockTickSeconds: TimeInterval = 15
    let chrome = PassthroughSubject<Void, Never>()
    let cards = PassthroughSubject<Bool, Never>()
    private var subscriptions: Set<AnyCancellable> = []
    private var pending: Task<Void, Never>?
    private var chromeDirty = false
    private var cardsDirty = false
    private var pendingCardIDs: Set<String> = []
    private(set) var changedCardIDs: Set<String>?
    private var liveDirty = false

    init(model: ChatViewModel) {
        self.model = model
        reviewersByPR = WorkBoardSectionItemsView.reviewerIndex(states: Array(model.liveWorkerStates.byRunID.values))
        model.objectWillChange.sink { [weak self] in
            self?.chromeDirty = true
            self?.schedule()
        }.store(in: &subscriptions)
        model.liveWorkerStates.objectWillChange.sink { [weak self] in
            self?.liveDirty = true
            self?.schedule()
        }.store(in: &subscriptions)
        observe(model.$products)
        observe(model.$projectsByProductID)
        observe(model.$tasksByProjectID)
        observe(model.$choresByProductID)
        observe(model.$productLevelTasksByProductID)
        observe(model.$productLevelRevisionsByProductID)
        observe(model.$dependenciesByProductID)
        model.$taskRuntimesByID.dropFirst().sink { [weak self, weak model] next in
            guard let model else { return }
            let changed = Set(next.keys).union(model.taskRuntimesByID.keys).filter {
                next[$0] != model.taskRuntimesByID[$0]
            }
            if !changed.isEmpty { self?.workDataChanged(taskIDs: changed) }
        }.store(in: &subscriptions)
        observe(model.$selectedWorkProductID)
        observe(model.$selectedProjectFilterIDs)
        observe(model.$filterToChoresOnly)
        observe(model.$includeChores)
        observe(model.$showBlockedOnly)
        observe(model.$showArchivedProjects)
        observe(model.$showParked)
        observe(model.$workSearchText)
        observe(model.$workBoardGrouping)
        observe(model.$navigator)
        observe(model.$selectedWorkCardID)
        observe(model.$revealHighlightID)
        observe(model.$revealScrollTarget)
        observe(model.$revealGeneration)
        observe(model.$depFrontierHighlightIDs)
        observe(model.$dragRefusalNotice)
        observe(model.$mergeFeedbackNotice)
        observe(model.$mergeErrorNoticesByTaskID)
        observe(model.$mergingWhenReadyIDs)
        observe(model.$queuedDispatchByID)
        observe(model.$doingSectionsByID)
        observe(model.$designDocStateByProjectID)
        observe(model.$deferredScopeAttentionsByProductID)
        observe(model.$deferredScopeActionInFlightIDs)
        observe(model.$operatorAnswerInFlightByTaskID)
        observe(model.$operatorAnswerErrorByTaskID)
        observe(model.$recentlyClearedCIPRs)
        observe(model.$recentlyClearedConflictPRs)
        observe(model.$ciFailureBadges)
        observe(model.$conflictResolutions)
        observe(model.$ciRemediations)
        observe(model.$retryingReviewGuideRootTaskIDs)
        observe(model.$revisionComposerTaskID)
        // Snapshots bake in `now`-relative text (countdowns, parked chip,
        // badge freshness windows). Rebuild periodically; the render value's
        // equality gate means only cards whose text changed republish.
        Timer.publish(every: Self.clockTickSeconds, on: .main, in: .common).autoconnect().sink { [weak self] _ in
            self?.cardsDirty = true
            self?.schedule()
        }.store(in: &subscriptions)
    }

    private func observe<Value>(_ publisher: Published<Value>.Publisher) {
        publisher.dropFirst().sink { [weak self] _ in
            guard self?.model?.suppressWorkCacheInvalidation != true else { return }
            self?.workDataChanged()
        }.store(in: &subscriptions)
    }

    func workDataChanged(taskIDs: Set<String>? = nil) {
        chromeDirty = true
        if let taskIDs { pendingCardIDs.formUnion(taskIDs) } else { cardsDirty = true }
        schedule()
    }

    private func schedule() {
        guard pending == nil else { return }
        pending = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(16)) } catch { return }
            self?.flush()
        }
    }

    /// Also used by deterministic render tests; reads happen after all setters
    /// and cache invalidations, never in Published's willSet callback.
    func flush() {
        pending?.cancel()
        pending = nil
        let rebuildChrome = chromeDirty
        let rebuildCards = cardsDirty
        let rebuildLive = liveDirty
        chromeDirty = false
        cardsDirty = false
        liveDirty = false
        if rebuildLive, let model {
            reviewersByPR = WorkBoardSectionItemsView.reviewerIndex(states: Array(model.liveWorkerStates.byRunID.values))
        }
        let rowIDs = pendingCardIDs
        pendingCardIDs.removeAll(keepingCapacity: true)
        if rebuildChrome { chrome.send() }
        if rebuildCards || !rowIDs.isEmpty {
            changedCardIDs = rebuildCards ? nil : rowIDs
            cards.send(false)
            changedCardIDs = nil
        }
        // A simultaneous keyed update must not consume unrelated live changes.
        if rebuildLive && !rebuildCards { cards.send(true) }
    }
}

/// A value boundary prevents an unrelated model publish from entering SwiftUI.
@MainActor
final class WorkPresentationValue<Value: Equatable>: ObservableObject {
    @Published private(set) var value: Value
    private var subscription: AnyCancellable?

    init<P: Publisher>(initial: Value, publisher: P) where P.Output == Value, P.Failure == Never {
        value = initial
        subscription = publisher.removeDuplicates().sink { [weak self] next in
            guard let self, value != next else { return }
            value = next
        }
    }

    init(updates: WorkPresentationUpdates, read: @escaping () -> Value) {
        value = read()
        subscription = updates.chrome.sink { [weak self] in
            guard let self else { return }
            let next = read()
            if next != value { value = next }
        }
    }
}


/// Only state read by the window's chrome, navigation and sheet presenters.
/// Row payloads and runtime dictionaries must never invalidate this boundary.
@MainActor
final class WindowPresentationUpdates: ObservableObject {
    @Published private(set) var generation: UInt64 = 0
    private var subscriptions: Set<AnyCancellable> = []

    init(model: ChatViewModel) {
        observe(model.$navigationMode.removeDuplicates())
        observe(model.$isConnected.removeDuplicates())
        observe(model.$isWorkSidebarHidden.removeDuplicates())
        observe(model.$workSearchText.removeDuplicates())
        observe(model.$selectedWorkProductID.removeDuplicates())
        observe(model.$selectedProjectFilterIDs.removeDuplicates())
        observe(model.$products.removeDuplicates())
        observe(model.$projectsByProductID.removeDuplicates())
        // Progress belongs to the loading indicator; only first arrival
        // changes the window's loading-versus-board structure.
        observe(model.$boardLoad.map { [weak model] tracker in
            model?.products.filter { tracker.isLoaded($0.id) }.map(\.id) ?? []
        }.removeDuplicates())
        observe(model.$plannerInspectorProjectID.removeDuplicates())
        observe(model.$editorialControlsProductID.removeDuplicates())
        observe(model.$pendingParkRequest.removeDuplicates())
        observe(model.$pendingPauseOverrideConfirmation.removeDuplicates())
        observe(model.$coordinatorModelRecreateConfirmation.removeDuplicates())
        observe(model.$showConnectionLostBanner.removeDuplicates())
        observe(model.$engineSupervisionState.removeDuplicates())
        observe(model.$engineHealthIssues.removeDuplicates())
        observe(model.$disconnectedActionNotice.removeDuplicates())
        observe(model.$hasUnsentActions.removeDuplicates())
        observe(model.$workErrorMessage.removeDuplicates())
        observe(model.$isRestartingEngine.removeDuplicates())
        observe(model.$isBossPanelCollapsed.removeDuplicates())
        observe(model.$bossPanelWidth.removeDuplicates())
        observe(model.$coordinatorUpdateAvailable.removeDuplicates())
        observe(model.$coordinatorAdapterUpdateAvailable.removeDuplicates())
        observe(model.$attachedCoordinatorBackend.removeDuplicates())
        observe(model.$navigator.map(\.mode).removeDuplicates())
        observe(model.$pendingWorkCreateRequest.map { $0?.id }.removeDuplicates())
        observe(model.$pendingWorkEditRequest.map { $0?.id }.removeDuplicates())
        observe(model.$criticalPriorityRequests.removeDuplicates())
        observe(model.$engineSettings)
        observe(model.$featureFlags)
    }

    private func observe<P: Publisher>(_ publisher: P) where P.Failure == Never {
        publisher.dropFirst().sink { [weak self] _ in
            self?.generation &+= 1
        }.store(in: &subscriptions)
    }
}

struct CoordinatorResetPresentation: Equatable {
    let waiting: Bool
    let failed: Bool
    let forced: Bool
    let reason: String?

    @MainActor init(model: ChatViewModel) {
        waiting = model.coordinatorResetWaiting
        failed = model.coordinatorResetDeliveryFailed
        forced = model.coordinatorResetForced
        reason = model.coordinatorResetDeliveryFailureReason
    }
}
