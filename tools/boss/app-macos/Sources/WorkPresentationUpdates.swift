import Combine
import Foundation

/// Rendering has a frame-sized trailing edge; engine events still apply in
/// arrival order immediately. One timer serves every mounted board/sidebar row.
@MainActor
final class WorkPresentationUpdates {
    enum CardRefreshMode {
        case data
        case liveOnly
        case clockTick
    }

    private weak var model: ChatViewModel?
    private(set) var reviewersByPR: [ReviewPRIdentity: [WorkerLiveState]] = [:]
    static let clockTickSeconds: TimeInterval = 15
    let chrome = PassthroughSubject<Void, Never>()
    let cards = PassthroughSubject<CardRefreshMode, Never>()
    private var subscriptions: Set<AnyCancellable> = []
    private var pending: Task<Void, Never>?
    private var chromeDirty = false
    private var cardsDirty = false
    private var clockTickDirty = false
    private var pendingCardIDs: Set<String> = []
    private(set) var changedCardIDs: Set<String>?
    private var liveDirty = false
    /// How many times each cause asked every mounted card to refresh. A keyed
    /// update never counts here, so a source that keeps growing is a field or
    /// code path that still defeats keying.
    private(set) var fullRefreshSources: [String: Int] = [:]

    init(model: ChatViewModel) {
        self.model = model
        reviewersByPR = WorkBoardSectionItemsView.reviewerIndex(states: Array(model.liveWorkerStates.byRunID.values))
        model.objectWillChange.sink { [weak self] in
            NavigatorWorkCounters.shared.record(.modelPublish)
            self?.chromeDirty = true
            self?.schedule()
        }.store(in: &subscriptions)
        model.liveWorkerStates.objectWillChange.sink { [weak self] in
            self?.liveDirty = true
            self?.schedule()
        }.store(in: &subscriptions)
        observe(model.$automationsByProductID)
        observe(model.$automationsFetchStateByProductID)
        observe(model.$products)
        observe(model.$projectsByProductID)
        observe(model.$tasksByProjectID)
        observe(model.$choresByProductID)
        observe(model.$productLevelTasksByProductID)
        observe(model.$productLevelRevisionsByProductID)
        observe(model.$dependenciesByProductID)
        observeKeyed(model.$taskRuntimesByID) { $0.taskRuntimesByID }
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
        model.$selectedWorkCardID.dropFirst().sink { [weak self, weak model] next in
            guard let model, !model.suppressWorkCacheInvalidation else { return }
            var changed: Set<String> = []
            for id in [model.selectedWorkCardID, next].compactMap({ $0 }) {
                changed.insert(id)
                if let parent = model.task(withID: id)?.parentTaskId { changed.insert(parent) }
            }
            if !changed.isEmpty { self?.workDataChanged(taskIDs: changed) }
        }.store(in: &subscriptions)
        observeOptionalID(model.$revealHighlightID) { $0.revealHighlightID }
        observeOptionalID(model.$revealScrollTarget) { $0.revealScrollTarget }
        observe(model.$revealGeneration)
        observeKeyedSet(model.$depFrontierHighlightIDs) { $0.depFrontierHighlightIDs }
        observeOptionalID(model.$dragRefusalNotice.map { $0?.taskID }) { $0.dragRefusalNotice?.taskID }
        observeOptionalID(model.$mergeFeedbackNotice.map { $0?.taskID }) { $0.mergeFeedbackNotice?.taskID }
        observeKeyed(model.$mergeErrorNoticesByTaskID) { $0.mergeErrorNoticesByTaskID }
        observeKeyedSet(model.$mergingWhenReadyIDs) { $0.mergingWhenReadyIDs }
        observeKeyed(model.$queuedDispatchByID) { $0.queuedDispatchByID }
        observeKeyed(model.$doingSectionsByID) { $0.doingSectionsByID }
        observe(model.$designDocStateByProjectID)
        observe(model.$deferredScopeAttentionsByProductID)
        observe(model.$deferredScopeActionInFlightIDs)
        observeKeyed(model.$operatorAnswerInFlightByTaskID) { $0.operatorAnswerInFlightByTaskID }
        observeKeyed(model.$operatorAnswerErrorByTaskID) { $0.operatorAnswerErrorByTaskID }
        observeKeyed(model.$aiReviewStartInFlightByTaskID) { $0.aiReviewStartInFlightByTaskID }
        observeKeyed(model.$aiReviewStartErrorByTaskID) { $0.aiReviewStartErrorByTaskID }
        observeKeyedSet(model.$aiReviewStartQueuedTaskIDs) { $0.aiReviewStartQueuedTaskIDs }
        observe(model.$recentlyClearedCIPRs)
        observe(model.$ciFailureBadges)
        observe(model.$conflictResolutions)
        observe(model.$ciRemediations)
        observeKeyedSet(model.$retryingReviewGuideRootTaskIDs) { $0.retryingReviewGuideRootTaskIDs }
        observeKeyed(model.$reviewGuideRequestErrors) { $0.reviewGuideRequestErrors }
        observeOptionalID(model.$revisionComposerTaskID) { $0.revisionComposerTaskID }
        // Snapshots bake in `now`-relative text (countdowns, parked chip,
        // badge freshness windows). Rebuild periodically; static done rows
        // without time-relative badges skip the clock tick.
        Timer.publish(every: Self.clockTickSeconds, on: .main, in: .common).autoconnect().sink { [weak self] _ in
            self?.noteClockTick()
        }.store(in: &subscriptions)
    }

    func noteClockTick() {
        clockTickDirty = true
        schedule()
    }

    private func observe<Value>(_ publisher: Published<Value>.Publisher, line: UInt = #line) {
        publisher.dropFirst().sink { [weak self] _ in
            guard self?.model?.suppressWorkCacheInvalidation != true else { return }
            self?.workDataChanged(source: "observed field at WorkPresentationUpdates.swift:\(line)")
        }.store(in: &subscriptions)
    }

    private func observe<Value: Equatable>(_ publisher: Published<Value>.Publisher, line: UInt = #line) {
        publisher.removeDuplicates().dropFirst().sink { [weak self] _ in
            guard self?.model?.suppressWorkCacheInvalidation != true else { return }
            self?.workDataChanged(source: "observed field at WorkPresentationUpdates.swift:\(line)")
        }.store(in: &subscriptions)
    }

    private func observeKeyed<Value: Equatable>(
        _ publisher: Published<[String: Value]>.Publisher,
        current: @escaping (ChatViewModel) -> [String: Value]
    ) {
        publisher.dropFirst().sink { [weak self, weak model] next in
            guard let model, !model.suppressWorkCacheInvalidation else { return }
            let prior = current(model)
            let changed = Set(next.keys).union(prior.keys).filter { next[$0] != prior[$0] }
            if !changed.isEmpty { self?.workDataChanged(taskIDs: changed) }
        }.store(in: &subscriptions)
    }

    private func observeKeyedSet(
        _ publisher: Published<Set<String>>.Publisher,
        current: @escaping (ChatViewModel) -> Set<String>
    ) {
        publisher.dropFirst().sink { [weak self, weak model] next in
            guard let model, !model.suppressWorkCacheInvalidation else { return }
            let changed = next.symmetricDifference(current(model))
            if !changed.isEmpty { self?.workDataChanged(taskIDs: changed) }
        }.store(in: &subscriptions)
    }

    private func observeOptionalID<P: Publisher>(
        _ publisher: P,
        current: @escaping (ChatViewModel) -> String?
    ) where P.Output == String?, P.Failure == Never {
        publisher.dropFirst().sink { [weak self, weak model] next in
            guard let model, !model.suppressWorkCacheInvalidation else { return }
            let prior = current(model)
            guard prior != next else { return }
            let changed = Set([prior, next].compactMap { $0 })
            if !changed.isEmpty { self?.workDataChanged(taskIDs: changed) }
        }.store(in: &subscriptions)
    }

    /// `taskIDs` names the cards that changed; `nil` refreshes every mounted
    /// card and is attributed to `source`. While a keyed update is applying,
    /// an unkeyed signal only marks it, and the update refreshes the cards it
    /// affects when it finishes.
    func workDataChanged(taskIDs: Set<String>? = nil, source: String = #function) {
        if taskIDs == nil, let keyed = model?.keyedCardRefresh {
            keyed.invalidated = true
            return
        }
        chromeDirty = true
        if let taskIDs {
            pendingCardIDs.formUnion(taskIDs)
        } else {
            cardsDirty = true
            fullRefreshSources[source, default: 0] += 1
        }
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
        let rebuildClock = clockTickDirty
        let rebuildLive = liveDirty
        if rebuildChrome || rebuildCards || rebuildLive {
            NavigatorWorkCounters.shared.record(.presentationFlush)
        }
        chromeDirty = false
        cardsDirty = false
        clockTickDirty = false
        liveDirty = false
        if rebuildLive, let model {
            reviewersByPR = WorkBoardSectionItemsView.reviewerIndex(states: Array(model.liveWorkerStates.byRunID.values))
        }
        let rowIDs = pendingCardIDs
        pendingCardIDs.removeAll(keepingCapacity: true)
        if rebuildChrome { chrome.send() }
        if rebuildCards || !rowIDs.isEmpty {
            changedCardIDs = rebuildCards ? nil : rowIDs
            cards.send(.data)
            changedCardIDs = nil
        }
        if rebuildClock && !rebuildCards {
            cards.send(.clockTick)
        }
        // A simultaneous keyed update must not consume unrelated live changes.
        if rebuildLive && !rebuildCards { cards.send(.liveOnly) }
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
///
/// INVARIANT: `WindowContentView` is `.equatable()` and re-renders only when
/// `WindowPresentationUpdates.generation` increments. Any `@Published` model
/// input read directly by `WindowContentView` (or its derived chrome helpers)
/// must be observed in `init(model:)` and covered by
/// `testEveryWindowInputBumpsGeneration`; otherwise window chrome stays stale.
/// Row payloads and runtime dictionaries (`tasksByProjectID`,
/// `taskRuntimesByID`, `doingSectionsByID`, `queuedDispatchByID`, etc.) must
/// never be added here.
///
/// The type itself is not `@MainActor`. XCTest enumerates classes with
/// `objc_copyClassList` on the main thread while holding the ObjC runtime
/// lock; realizing a MainActor-isolated `ObservableObject` runs its
/// metadata update under that lock and deadlocks against `_dispatch_once`.
/// Init still runs on the main actor because it subscribes to
/// `ChatViewModel`. Generic `observe` specializations stay local to `init`
/// so they are not part of the class metadata XCTest realizes.
final class WindowPresentationUpdates: ObservableObject {
    @Published private(set) var generation: UInt64 = 0
    private(set) var recentTriggers: [String] = []
    private var subscriptions: Set<AnyCancellable> = []

    @MainActor
    init(model: ChatViewModel) {
        func observe<P: Publisher>(_ name: String, _ publisher: P) where P.Failure == Never {
            publisher.dropFirst().sink { [weak self] _ in
                guard let self else { return }
                if recentTriggers.count < 16 { recentTriggers.append(name) }
                generation &+= 1
            }.store(in: &subscriptions)
        }
        observe("navigationMode", model.$navigationMode.removeDuplicates())
        observe("isConnected", model.$isConnected.removeDuplicates())
        observe("isWorkSidebarHidden", model.$isWorkSidebarHidden.removeDuplicates())
        observe("isAutomationsSidebarHidden", model.$isAutomationsSidebarHidden.removeDuplicates())
        observe("workSearchText", model.$workSearchText.removeDuplicates())
        observe("selectedWorkProductID", model.$selectedWorkProductID.removeDuplicates())
        observe("selectedProjectFilterIDs", model.$selectedProjectFilterIDs.removeDuplicates())
        observe("products", model.$products.removeDuplicates())
        observe("productListLoad", model.$productListLoad.removeDuplicates())
        observe("projectsByProductID", model.$projectsByProductID.removeDuplicates())
        // Progress belongs to the loading indicator; only first arrival
        // changes the window's loading-versus-board structure.
        observe("boardLoad", model.$boardLoad.map { [weak model] tracker in
            model?.products.filter { tracker.isLoaded($0.id) }.map(\.id) ?? []
        }.removeDuplicates())
        observe("plannerInspectorProjectID", model.$plannerInspectorProjectID.removeDuplicates())
        observe("editorialControlsProductID", model.$editorialControlsProductID.removeDuplicates())
        observe("pendingParkRequest", model.$pendingParkRequest.removeDuplicates())
        observe("pendingPauseOverrideConfirmation", model.$pendingPauseOverrideConfirmation.removeDuplicates())
        observe("coordinatorModelRecreateConfirmation", model.$coordinatorModelRecreateConfirmation.removeDuplicates())
        observe("showConnectionLostBanner", model.$showConnectionLostBanner.removeDuplicates())
        observe("engineSupervisionState", model.$engineSupervisionState.removeDuplicates())
        observe("engineHealthIssues", model.$engineHealthIssues.removeDuplicates())
        observe("disconnectedActionNotice", model.$disconnectedActionNotice.removeDuplicates())
        observe("hasUnsentActions", model.$hasUnsentActions.removeDuplicates())
        observe("workErrorMessage", model.$workErrorMessage.removeDuplicates())
        observe("isRestartingEngine", model.$isRestartingEngine.removeDuplicates())
        observe("isBossPanelCollapsed", model.$isBossPanelCollapsed.removeDuplicates())
        observe("bossPanelWidth", model.$bossPanelWidth.removeDuplicates())
        observe("coordinatorUpdateAvailable", model.$coordinatorUpdateAvailable.removeDuplicates())
        observe("coordinatorAdapterUpdateAvailable", model.$coordinatorAdapterUpdateAvailable.removeDuplicates())
        observe("attachedCoordinatorBackend", model.$attachedCoordinatorBackend.removeDuplicates())
        observe("navigator.mode", model.$navigator.map(\.mode).removeDuplicates())
        observe("pendingWorkCreateRequest", model.$pendingWorkCreateRequest.map { $0?.id }.removeDuplicates())
        observe("pendingWorkEditRequest", model.$pendingWorkEditRequest.map { $0?.id }.removeDuplicates())
        observe("criticalPriorityRequests", model.$criticalPriorityRequests.removeDuplicates())
        observe("engineSettings", model.$engineSettings.removeDuplicates())
        observe("featureFlags", model.$featureFlags.removeDuplicates())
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
