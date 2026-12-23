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
        var exists = true
        var feedback: String? = nil
        var error: String? = nil

        var isVisible: Bool {
            task.prURL?.isEmpty == false && task.navigator?.root?.mergeEvidence == nil && task.status != "done"
        }

        func disabledReason(isReadOnly: Bool) -> String? {
            disabledReason ?? (isReadOnly ? "Item is read-only" : nil)
        }

        func caption(isReadOnly: Bool) -> String? {
            requesting ? nil : disabledReason(isReadOnly: isReadOnly)
        }

        var disabledReason: String? {
            if !exists { return "Item was removed" }
            if task.navigator?.root?.mergeEvidence != nil { return "PR is merged" }
            if task.status == "done" { return "Item is complete" }
            if task.deletedAt != nil || task.status == "archived" { return "Item is archived" }
            if task.mergeQueueState != nil { return "Merge already requested" }
            if !task.isMergeWhenReadyEligible {
                if let blocked = task.designPlanSignoff?.mergeBlockedReason, task.designPlanSignoff?.blocksMerge == true {
                    return blocked
                }
                if task.blockedReason == "review_feedback" { return "Resolve review feedback before requesting a merge" }
                if task.blockedReason == "merge_conflict" { return "Resolve the merge conflict state before requesting a merge" }
                return "Item must be ready for review before requesting a merge"
            }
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
            // Merge controls do not display prose, and confirmation reads the
            // current task by id. Brief edits must not invalidate this subtree.
            var current = model.task(withID: task.id) ?? task
            current.description = ""
            current.updatedAt = ""
            return Value(task: current, connected: model.isConnected,
                  requesting: model.mergingWhenReadyIDs.contains(task.id), exists: model.task(withID: task.id) != nil,
                  feedback: model.mergeFeedbackNotice.flatMap { $0.taskID == task.id ? $0.message : nil },
                  error: model.mergeErrorNoticesByTaskID[task.id])
        })
    }

    var body: some View {
        let value = state.value
        let task = value.task
        if value.isVisible {
            let reason = value.disabledReason(isReadOnly: isReadOnly)
            VStack(alignment: .leading, spacing: 6) {
                HStack(spacing: 8) {
                    MergeWhenReadyControl(
                        isRequesting: value.requesting, style: .regular,
                        workItemID: task.id, surface: surface,
                        designPlanSignoff: task.designPlanSignoff,
                        onPresentConfirmation: { model.presentInitialMergeConfirmation(for: task.id) },
                        onConfirmWithSignoff: { captured in
                            guard !isReadOnly, let live = model.task(withID: task.id),
                                  Value(task: live, connected: model.isConnected,
                                        requesting: model.mergingWhenReadyIDs.contains(task.id)).disabledReason == nil else {
                                MergeWhenReadyConsent.record("click_dropped", workItemID: task.id, surface: surface, ["reason": "surface_guard"])
                                return
                            }
                            model.mergeWhenReady(for: live, origin: origin, consent: .captured(captured))
                        }
                    )
                    .disabled(reason != nil)
                    .overlay {
                        if let reason {
                            BlockedMergePressRecorder {
                                MergeClickLedger.shared.recordBlockedPress(workItemID: task.id, surface: surface, reason: reason)
                            }
                        }
                    }
                    .help(reason ?? "Queue this PR for merging once all required checks pass")
                    if let caption = value.caption(isReadOnly: isReadOnly) {
                        Text(caption).font(.caption).foregroundStyle(.secondary)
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

/// Invisible layer over a disabled Merge control. A disabled button swallows
/// presses without running its action, so without this a press on it leaves
/// no trace. It only records the attempt; nothing is activated, nothing is
/// drawn, and accessibility sees the disabled button underneath unchanged.
struct BlockedMergePressRecorder: View {
    let onPress: () -> Void

    var body: some View {
        Color.clear
            .contentShape(Rectangle())
            .onTapGesture(perform: onPress)
            .accessibilityHidden(true)
    }
}
