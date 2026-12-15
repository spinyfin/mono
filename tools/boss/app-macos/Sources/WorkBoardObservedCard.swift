import Combine
import SwiftUI

struct WorkCardRenderValue: Equatable {
    let task: WorkTask
    let snapshot: WorkCardSnapshot
    let isRevealed: Bool
    let dragRefusal: ChatViewModel.DragRefusalNotice?
    let mergeFeedbackMessage: String?
    let mergeErrorMessage: String?
    let isRequestingMerge: Bool
    let revealGeneration: UUID
    let isRevealTarget: Bool
    let revisionComposerPresented: Bool
    let findingsTooltip: String
    let parkMenuAction: ParkMenuAction
    let runtime: WorkTaskRuntime?
}

/// INVARIANT: `refresh` (and the snapshot it builds) may read only model
/// state that `WorkPresentationUpdates` observes (its `observe(model.$...)`
/// list, `invalidateWorkCache`, or the live store). A new card input that is
/// not added there leaves cards stale; `testEveryCardInputRepublishesItsRow`
/// guards the current list.
@MainActor
final class WorkCardRenderState: ObservableObject {
    @Published private(set) var value: WorkCardRenderValue?
    private var subscription: AnyCancellable?
    private var lastLiveState: WorkerLiveState?
    private var lastWorkerCheck: LiveWorkerStateStore.CheckState?
    private var lastAttached: [WorkerLiveState] = []
    private var lastPRCheck: LiveWorkerStateStore.CheckState?
    private var style: KanbanBoardStyle
    /// Set once a hidden card has rendered its hidden state (no selection, so
    /// no popover). It then waits for the board to come back, which
    /// republishes every card.
    private var settledWhileHidden = false

    init(model: ChatViewModel, id: String, column: WorkBoardColumnKey, style: KanbanBoardStyle) {
        self.style = style
        refresh(model: model, id: id, column: column, mode: .data)
        subscription = model.presentationUpdates.cards.sink { [weak self, weak model] mode in
            guard let model else { return }
            if mode == .data, let changed = model.presentationUpdates.changedCardIDs, !changed.contains(id) { return }
            self?.refresh(model: model, id: id, column: column, mode: mode)
        }
    }

    func updateStyle(_ style: KanbanBoardStyle, model: ChatViewModel, id: String, column: WorkBoardColumnKey) {
        self.style = style
        refresh(model: model, id: id, column: column, mode: .data)
    }

    private func refresh(model: ChatViewModel, id: String, column: WorkBoardColumnKey, mode: WorkPresentationUpdates.CardRefreshMode) {
        let prCheck = model.liveWorkerStates.prChecksByTaskID[id]
        if mode == .liveOnly && prCheck == lastPRCheck && column != .doing && column != .review { return }
        let isHidden = model.navigator.mode != .kanban
        if isHidden && settledWhileHidden { return }
        if mode != .liveOnly { settledWhileHidden = isHidden }
        NavigatorWorkCounters.shared.record(.cardRefresh)
        guard let task = model.task(withID: id) else {
            if value != nil { value = nil }
            return
        }
        if mode == .clockTick && column == .done
            && task.parkedAt == nil
            && value?.snapshot.parked == nil
            && model.recentlyClearedCIPRs.isEmpty
            && model.recentlyClearedConflictPRs.isEmpty {
            return
        }
        let resolved = model.attachedWorkersForStatus(for: task, column: column)
        let live = resolved.live
        let attached = resolved.attached
        let check = resolved.check
        if mode == .liveOnly && live == lastLiveState && attached == lastAttached && check == lastWorkerCheck && prCheck == lastPRCheck { return }
        lastWorkerCheck = check
        lastPRCheck = prCheck
        lastLiveState = live
        lastAttached = attached
        let snapshot = model.workCardSnapshot(
            for: task, column: column,
            isSelected: model.navigator.mode == .kanban && model.selectedWorkCardID == id,
            isFrontierHighlighted: model.depFrontierHighlightIDs.contains(id) || model.selectedRevisionParentID == id,
            boardStyle: style, liveState: live, attachedWorkers: attached)
        // Only the selection popover renders the brief. Selection refreshes
        // from the authoritative model before mounting that popover; carrying
        // hidden prose here would invalidate the card's AppKit layout anyway,
        // even when its equatable card body correctly skips evaluation.
        var renderedTask = task
        if !snapshot.isSelected {
            renderedTask.description = ""
            renderedTask.updatedAt = ""
        }
        let next = WorkCardRenderValue(
            task: renderedTask, snapshot: snapshot,
            isRevealed: model.revealHighlightID == id,
            dragRefusal: model.dragRefusalNotice?.taskID == id ? model.dragRefusalNotice : nil,
            mergeFeedbackMessage: model.mergeFeedbackNotice?.taskID == id ? model.mergeFeedbackNotice?.message : nil,
            mergeErrorMessage: model.mergeErrorNoticesByTaskID[id],
            isRequestingMerge: model.mergingWhenReadyIDs.contains(id),
            revealGeneration: model.revealGeneration, isRevealTarget: model.revealScrollTarget == id,
            revisionComposerPresented: model.revisionComposerTaskID == id,
            findingsTooltip: model.aiReviewFindingsTooltipNote(revisionID: task.aiReviewFindingsRevisionId),
            parkMenuAction: model.parkMenuAction(for: task), runtime: model.taskRuntime(for: id))
        if next != value { value = next }
    }
}

/// The list carries ids; only a mounted row observes its own render value.
struct WorkBoardObservedCard: View, @MainActor Equatable {
    let id: String
    let column: WorkBoardColumnKey
    let style: KanbanBoardStyle
    let model: ChatViewModel
    @StateObject private var state: WorkCardRenderState

    init(id: String, column: WorkBoardColumnKey, style: KanbanBoardStyle, model: ChatViewModel) {
        self.id = id
        self.column = column
        self.style = style
        self.model = model
        _state = StateObject(wrappedValue: WorkCardRenderState(model: model, id: id, column: column, style: style))
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.id == rhs.id && lhs.column == rhs.column && lhs.style == rhs.style && lhs.model === rhs.model
    }

    var body: some View {
        if let value = state.value {
            WorkBoardCardItem(
                task: value.task, column: column, snapshot: value.snapshot,
                model: model,
                revisionHighlight: model.revisionHighlightState(for: id),
                isRevealed: value.isRevealed, dragRefusal: value.dragRefusal,
                mergeFeedbackMessage: value.mergeFeedbackMessage,
                mergeErrorMessage: value.mergeErrorMessage,
                isRequestingMerge: value.isRequestingMerge)
                .background {
                    RevealCardViewport(cardID: id, generation: value.revealGeneration,
                        isTarget: value.isRevealTarget, model: model)
                        .allowsHitTesting(false)
                }
                .onChange(of: style) { _, style in
                    state.updateStyle(style, model: model, id: id, column: column)
                }
        }
    }
}
