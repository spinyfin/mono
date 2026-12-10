import SwiftUI

/// The "Merge while revisions are open?" confirmation, shared by every
/// surface that can trigger `ChatViewModel.mergeWhenReady(for:origin:)`.
///
/// Each call site passes its `surface` (board vs review-guide viewer).
/// `MergeRevisionConfirmation.origin` records which surface initiated the
/// merge; this modifier only presents when that origin matches this
/// surface — or, if the viewer has since closed, when this is the board,
/// so a confirmation always has a window to appear in. Confirm, cancel,
/// and dismiss pass the presented confirmation's `workItemID` and ignore
/// callbacks whose decision ID no longer matches `pendingMergeRevisionConfirmation`, so
/// a stale click in a second window cannot confirm or cancel a different
/// queued task.
struct MergeRevisionConfirmationAlert: ViewModifier {
    let model: ChatViewModel
    @StateObject private var presentation: WorkPresentationValue<ChatViewModel.MergeRevisionConfirmation?>

    init(model: ChatViewModel, surface: ChatViewModel.MergeRevisionConfirmationOrigin) {
        self.model = model
        _presentation = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            model.mergeRevisionConfirmation(for: surface)
        })
    }

    func body(content: Content) -> some View {
        let presented = presentation.value
        content.alert(
            "Merge while revisions are open?",
            isPresented: Binding(
                get: { presentation.value != nil },
                set: { newValue in
                    if !newValue, let presented {
                        model.cancelMergeRevisionConfirmation(workItemID: presented.workItemID, confirmationID: presented.id)
                    }
                }
            ),
            presenting: presented,
            actions: { confirmation in
                Button("Cancel", role: .cancel) {
                    model.cancelMergeRevisionConfirmation(workItemID: confirmation.workItemID, confirmationID: confirmation.id)
                }
                Button("Merge anyway") {
                    model.confirmMergeRevision(workItemID: confirmation.workItemID, confirmationID: confirmation.id)
                }
            },
            message: { confirmation in
                Text(confirmation.alertMessage)
            }
        )
    }
}

extension View {
    func mergeRevisionConfirmationAlert(
        model: ChatViewModel,
        surface: ChatViewModel.MergeRevisionConfirmationOrigin
    ) -> some View {
        modifier(MergeRevisionConfirmationAlert(model: model, surface: surface))
    }
}
