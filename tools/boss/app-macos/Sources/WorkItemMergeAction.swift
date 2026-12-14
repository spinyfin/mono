import SwiftUI

/// A persistent merge entry point, independent of generated review content.
/// Eligibility stays in the same task projection used by kanban cards.
struct WorkItemMergeAction: View {
    let model: ChatViewModel
    let surface: String
    var origin: ChatViewModel.MergeRevisionConfirmationOrigin = .board
    var isReadOnly = false
    let showsFeedback: Bool
    @StateObject private var state: WorkPresentationValue<Value>

    struct Value: Equatable {
        let task: WorkTask
        let connected: Bool
        let requesting: Bool
        var feedback: String? = nil
        var error: String? = nil

        var disabledReason: String? {
            if task.navigator?.root?.mergeEvidence != nil { return "PR is merged" }
            if task.status == "done" { return "Item is complete" }
            if task.deletedAt != nil || task.status == "archived" { return "Item is archived" }
            if task.mergeQueueState != nil { return "Merge already requested" }
            if !task.isMergeWhenReadyEligible { return "Item is not ready for a merge request" }
            if !connected { return "Reconnect to Boss to request a merge" }
            if requesting { return "Requesting merge…" }
            return nil
        }
    }

    init(model: ChatViewModel, task: WorkTask, surface: String,
         origin: ChatViewModel.MergeRevisionConfirmationOrigin = .board, isReadOnly: Bool = false,
         showsFeedback: Bool = false) {
        self.model = model
        self.surface = surface
        self.origin = origin
        self.isReadOnly = isReadOnly
        self.showsFeedback = showsFeedback
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            Value(task: model.task(withID: task.id) ?? task, connected: model.isConnected,
                  requesting: model.mergingWhenReadyIDs.contains(task.id),
                  feedback: model.mergeFeedbackNotice.flatMap { $0.taskID == task.id ? $0.message : nil },
                  error: model.mergeErrorNoticesByTaskID[task.id])
        })
    }

    var body: some View {
        let value = state.value
        let task = value.task
        if task.prURL?.isEmpty == false {
            let reason = isReadOnly ? "Item is read-only" : value.disabledReason
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    MergeWhenReadyControl(
                        isRequesting: value.requesting, style: .regular,
                        workItemID: task.id, surface: surface,
                        onPresentConfirmation: { model.presentInitialMergeConfirmation(for: task.id) },
                        onConfirm: { model.mergeWhenReady(for: task, origin: origin) }
                    )
                    .disabled(reason != nil)
                    .help(reason ?? "Queue this PR for merging once all required checks pass")
                    if let reason {
                        Text(reason).font(.caption).foregroundStyle(.secondary)
                    }
                }
                if showsFeedback {
                    if let feedback = value.feedback {
                        WorkMergeFeedbackBanner(message: feedback) { model.clearMergeFeedback() }
                    } else if let error = value.error {
                        WorkMergeFeedbackBanner(message: error) { model.clearMergeError(for: task.id) }
                    }
                }
            }
        }
    }
}
